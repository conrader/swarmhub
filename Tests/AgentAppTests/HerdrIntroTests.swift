import Foundation
import Testing
@testable import AgentApp

// "About you" and the main bot's first conversation.

@Test func aboutYouAdditionsAreReadFromAReplyAndKeptAsLines() {
    let reply = "Noted.\n\n```swarmhub\n{\"op\":\"about_you\",\"add\":[\" Goes by Sam. \",\"goes by sam.\",\"Keeps a bakery's books.\"]}\n```"
    #expect(HerdrAboutYou.additions(in: reply) == ["Goes by Sam.", "Keeps a bakery's books."], "one line each, none twice")
    #expect(HerdrAboutYou.additions(in: "```swarmhub\n{\"op\":\"about_you\",\"add\":\"Line one\\nline two\"}\n```") == ["Line one line two"])
    #expect(HerdrAboutYou.additions(in: "no block").isEmpty && HerdrAboutYou.additions(in: "```swarmhub\n{\"op\":\"about_you\",\"add\":\"Half").isEmpty
        && HerdrAboutYou.additions(in: "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"X\"}\n```").isEmpty, "nothing from plain text, an unfinished block or another op")
    #expect(HerdrAboutYou.adding("Likes short answers.", to: "Goes by Sam.") == "Goes by Sam.\nLikes short answers." && HerdrAboutYou.adding("goes by sam.", to: "Goes by Sam.") == "Goes by Sam.")
    #expect(HerdrAboutYou.adding("x", to: String(repeating: "a", count: HerdrAboutYou.limit)) == nil, "a full text takes no more")
    #expect(HerdrAboutYou.note("") == "" && HerdrAboutYou.note(" Goes by Sam. ") == HerdrAboutYou.lead + "\nGoes by Sam.")
    #expect(HerdrAboutYou.additions(in: HerdrAboutYou.how).count == 1 && HerdrAboutYou.how.contains(HerdrAboutYou.marker), "the how-to's own example parses")
}

@Test func aLongAboutYouIsKeptUpToTheRaisedLimit() {
    #expect(HerdrAboutYou.limit == 4_000 && HerdrAboutYou.byteLimit == 5_000)
    // Far past the old 800 characters an addition still joins the text; the new ceiling holds to the character.
    let long = String(repeating: "a", count: 3_900)
    #expect(HerdrAboutYou.clean(long) == long && HerdrAboutYou.adding("Likes tea.", to: long) == long + "\nLikes tea.")
    #expect(HerdrAboutYou.adding(String(repeating: "b", count: 99), to: long)?.count == HerdrAboutYou.limit, "exactly full")
    #expect(HerdrAboutYou.adding(String(repeating: "b", count: 100), to: long) == nil, "one character too many")
    #expect(HerdrAboutYou.capped(String(repeating: "a", count: 5_000)).count == HerdrAboutYou.limit)
    // A script with several bytes to a character reaches the byte ceiling first, on a character boundary.
    let snow = HerdrAboutYou.clean(String(repeating: "雪", count: 4_000))
    #expect(snow == String(repeating: "雪", count: 1_666) && HerdrAboutYou.adding("xxx", to: snow) == nil)
    #expect(HerdrAboutYou.note(snow).utf8.count <= HerdrClient.instructionsBytes, "a running agent can be told all of it at once")
    // The counter in Settings names the ceiling that is reached first.
    #expect(AboutYouCopy.count("") == "0 of 4000 characters" && AboutYouCopy.count(long) == "3900 of 4000 characters" && AboutYouCopy.count(snow) == "4998 of 5000 bytes")
    // Cut to a smaller room, the text ends with a whole line or a whole word.
    #expect(HerdrAboutYou.excerpt("Goes by Sam.\nLikes tea.", bytes: 18) == "Goes by Sam." && HerdrAboutYou.excerpt("Goes by Sam.", bytes: 9) == "Goes by" && HerdrAboutYou.excerpt("Goes", bytes: -1) == "")
    #expect(HerdrAboutYou.note("Goes by Sam.", bytes: 20) == "", "no lead without text")
    let intro = HerdrIntro.note(name: "Robin", about: Array(repeating: "Likes short answers.", count: 190).joined(separator: "\n"), again: true)
    #expect(intro.contains("only its beginning") && intro.utf8.count < 2_800 + HerdrIntro.aboutBytes + 200, "a long text leaves the introduction small (\(intro.utf8.count) bytes)")
}

@MainActor @Test func rememberWorksPastTheOldLimitAndALongTextNeverCrowdsOutAMessage() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in MockBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let main = Bot(name: "Robin", persona: String(repeating: "x", count: 1_000), backend: .herdr); main.canManageBots = true
    store.bots = [main]
    store.setHerdrToken("t", for: store.herdrServers[0])
    let long = (100..<140).map { "Fact \($0): " + String(repeating: "a", count: 80) }.joined(separator: "\n")
    store.aboutYou = long
    #expect(store.aboutYou == long && long.count > 3_600)
    main.messages = [ChatMessage(role: .assistant, content: "Noted.\n\n```swarmhub\n{\"op\":\"about_you\",\"add\":\"Likes tea.\"}\n```")]
    let pending = try #require(store.pendingAboutYou(for: main).first)
    #expect(store.acceptAboutYou(pending) && store.aboutYou == long + "\nLikes tea." && store.pendingAboutYou(for: main).isEmpty)

    // A new agent reads all of it beside a short message. A message that needs the room gets it: the task stays
    // within what the server takes, and the agent is told the whole text with its next message.
    let backend = try store.herdrBackend(for: main)
    let standing = try #require(backend.standingInstructions), note = try #require(backend.aboutYou)
    #expect(note.hasSuffix("Likes tea.") && backend.launchInstructions == standing + "\n\n" + note)
    for hasFiles in [false, true] {
        let most = HerdrClient.firstMessageBudget(instructions: standing, hasFiles: hasFiles)
        #expect(most > 0)
        for size in [2, most / 2, most] {
            let text = String(repeating: "m", count: size)
            let instructions = try #require(backend.launchInstructions(besideMessage: size, hasFiles: hasFiles))
            let task = HerdrClient.firstTask(text, instructions: instructions)
            #expect(task.utf8.count <= (hasFiles ? 12 * 1024 : HerdrClient.taskBytes) && instructions.hasPrefix(standing) && task.hasSuffix(text))
            #expect(size <= HerdrClient.firstMessageBudget(instructions: instructions, hasFiles: hasFiles), "the message is not refused")
            let later = HerdrClient.notes(reminder: nil, once: [], tasks: [task], changing: [(HerdrAboutYou.lead, note)])
            #expect(later == (task.contains(note) ? [] : [note]))
        }
    }
    let crowded = HerdrClient.firstMessageBudget(instructions: standing, hasFiles: true)
    #expect(backend.launchInstructions(besideMessage: crowded, hasFiles: true) == standing)

    // An oversized persona stays capped in standingInstructions, and firstTaskPrefix never exceeds taskBytes.
    let solo = Bot(name: "Solo", persona: String(repeating: "p", count: 20_000), backend: .herdr)
    let soloBackend = try store.herdrBackend(for: solo)
    #expect((soloBackend.standingInstructions?.utf8.count ?? 0) <= HerdrClient.instructionsBytes + HerdrClient.notesBytes)
    #expect(HerdrClient.firstMessageBudget(instructions: soloBackend.standingInstructions, hasFiles: false) > 0)
    #expect(HerdrClient.firstTask("", instructions: String(repeating: "p", count: 20_000)).utf8.count <= HerdrClient.taskBytes)

    // At the new ceiling Remember still says that the text is full, and the addition stays offered.
    store.aboutYou = String(repeating: "a", count: 5_000)
    #expect(store.aboutYou.count == HerdrAboutYou.limit)
    main.messages.append(ChatMessage(role: .assistant, content: "Also.\n\n```swarmhub\n{\"op\":\"about_you\",\"add\":\"Likes jam.\"}\n```"))
    let refused = try #require(store.pendingAboutYou(for: main).first)
    #expect(!store.acceptAboutYou(refused) && store.aboutYou.count == HerdrAboutYou.limit && store.pendingAboutYou(for: main) == [refused])
}

@Test func theKickOffNoteAsksForAGreetingAndOneQuestionAtATime() {
    let note = HerdrIntro.note(name: "Robin", projects: "Settings → Servers → Projects")
    #expect(note.hasPrefix(HerdrIntro.lead) && note.contains("Robin") && note.contains("Settings → Servers → Projects") && note.contains("ONE per reply") && note.contains("skip"))
    #expect(note.utf8.count < 2_800, "it fits beside full instructions in a first task (\(note.utf8.count) bytes)")
    #expect(HerdrAboutYou.additions(in: note).isEmpty && HerdrBotRequest.requests(in: note).isEmpty, "the note itself asks the app for nothing")
    let again = HerdrIntro.note(name: "Robin", about: "Goes by Sam.", again: true)
    #expect(again.contains("Goes by Sam.") && !again.contains("just finished setting you up") && again.contains("cannot add project servers"))
    #expect(!note.contains("cross-AI reviewer"), "single or unknown AI does not mention cross-AI review")
    let multiAI = HerdrIntro.note(name: "Robin", projects: "Settings → Servers → Projects", connectedAIs: ["Codex", "Claude", "Claude"])
    #expect(multiAI.contains("Multiple AIs are connected (Claude, Codex)") && multiAI.contains("cross-AI reviewer"))
    #expect(multiAI.utf8.count < 2_800, "multi-AI intro stays within the first-task budget (\(multiAI.utf8.count) bytes)")
}

@MainActor @Test func everyBotReadsAboutYouAndOnlyTheMainBotProposesAdditions() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in MockBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let main = Bot(name: "Robin", backend: .herdr), other = Bot(name: "Infra", backend: .herdr); main.canManageBots = true
    store.bots = [main, other]
    store.setHerdrToken("t", for: store.herdrServers[0])
    #expect(try store.herdrBackend(for: other).aboutYou == "" && store.herdrBackend(for: main).aboutHow == HerdrAboutYou.how && store.herdrBackend(for: other).aboutHow == nil)
    store.aboutYou = "  Goes by Sam.  "
    #expect(store.aboutYou == "Goes by Sam.")
    let told = try store.herdrBackend(for: other)
    #expect(told.aboutYou == HerdrAboutYou.note("Goes by Sam.") && told.launchInstructions?.contains("Goes by Sam.") == true, "a new agent of any bot reads it")
    #expect(told.rosters.contains { $0.lead == HerdrAboutYou.lead }, "and a running agent is told when it changed")
    // The main bot proposes; nothing is saved until the person says so.
    main.messages = [ChatMessage(role: .user, content: "Call me Sam, I keep a bakery's books."),
                     ChatMessage(role: .assistant, content: "Noted.\n\n```swarmhub\n{\"op\":\"about_you\",\"add\":[\"Goes by Sam.\",\"Keeps a bakery's books.\"]}\n```")]
    let pending = store.pendingAboutYou(for: main)
    #expect(pending.map(\.text) == ["Keeps a bakery's books."], "what the text already says is not offered again")
    #expect(store.aboutYou == "Goes by Sam.")
    #expect(store.acceptAboutYou(pending[0]) && store.aboutYou == "Goes by Sam.\nKeeps a bakery's books." && store.pendingAboutYou(for: main).isEmpty)
    other.messages = main.messages
    #expect(store.pendingAboutYou(for: other).isEmpty, "another bot's block proposes nothing")
    main.messages.append(ChatMessage(role: .assistant, content: "Also.\n\n```swarmhub\n{\"op\":\"about_you\",\"add\":\"Likes tea.\"}\n```"))
    let next = store.pendingAboutYou(for: main)
    store.dismissAboutYou(next[0])
    #expect(next.map(\.text) == ["Likes tea."] && store.pendingAboutYou(for: main).isEmpty && !store.aboutYou.contains("tea"), "Don't save keeps it out, and it is not offered again")
}

@MainActor @Test func theIntroductionIsSentOnceAndOfferedQuietlyToAMainBotFromBefore() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in MockBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let main = Bot(name: "Robin", backend: .herdr), other = Bot(name: "Infra", backend: .herdr); main.canManageBots = true
    store.bots = [main, other]
    #expect(store.offersHerdrIntro(main) && !store.offersHerdrIntro(other), "a main bot that never introduced itself offers to; no other bot does")
    #expect(!store.startHerdrIntro(for: other) && other.messages.isEmpty, "only a main bot is asked")
    store.dismissHerdrIntro(main)
    #expect(!store.offersHerdrIntro(main) && main.messages.isEmpty, "Not now puts the offer away and sends nothing")
    #expect(store.startHerdrIntro(for: main, again: true), "the menu still asks for it")
    let sent = try #require(main.messages.first)
    #expect(sent.role == .user && sent.metadata[HerdrIntro.Key.kind] == HerdrIntro.again && sent.content.hasPrefix(HerdrIntro.lead) && store.isAppWritten(sent))
    #expect(store.herdrIntroState(main) == AppStore.introStarted && !store.offersHerdrIntro(main))
    // The chat and the sidebar never show the note as the person's words.
    #expect(SidebarFragment.text(messages: [sent], draft: nil, isWorking: false, archiveNewest: nil) == "", "the sidebar shows nothing of the note")
    #expect(HerdrIntro.caption(bot: "Robin", again: false).contains("Robin") && ManageBotsAction.getToKnowMe.request == nil && ManageBotsAction.newBot.request != nil)
}

@Test func aProposedAdditionReadsAsOnePlainLineUnderTheReply() {
    #expect(SwarmhubSummary.lines(in: "Noted.\n\n```swarmhub\n{\"op\":\"about_you\",\"add\":\"x\"}\n```").map(\.summary) == ["Noted something about you"])
}
