import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// The four places of the list: who needs the person, who works, who has finished, who rests.
@MainActor @Suite struct ChatStandingTests {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)

    // MARK: State to place, sentence and time

    @Test func everyStateHasOnePlace() {
        #expect(ChatStanding.place(need: true, works: true, unread: true) == .needsYou)
        #expect(ChatStanding.place(need: true, works: false, unread: false) == .needsYou)
        #expect(ChatStanding.place(need: false, works: true, unread: true) == .working)
        #expect(ChatStanding.place(need: false, works: false, unread: true) == .finished)
        #expect(ChatStanding.place(need: false, works: false, unread: false) == .resting)
    }

    @Test func aBlockedPromptShowsItsQuestionAndOnlyOpensTheChat() {
        let prompt = HerdrPrompt(program: "Codex", question: "Quill\nMay I read your bank export for November?\n1. Yes\n2. No", since: now.addingTimeInterval(-720))
        let standing = ChatStanding(ChatFacts(need: .prompt(prompt), works: true, unread: true, workingLine: "Running a command"))
        #expect(standing.place == .needsYou)
        #expect(standing.sentence == "May I read your bank export for November?")
        #expect(standing.since == prompt.since)
        #expect(standing.action == .lookFirst)
    }

    @Test func aPromptWithoutAQuestionStillSaysOnePlainSentence() {
        func say(_ question: String, signIn: Bool = false) -> String {
            PromptSentence.of(HerdrPrompt(program: "Codex", needsSignIn: signIn, question: question, since: now))
        }
        #expect(say("") == L10n.tr("Is asking you something"))
        #expect(say("$ rm -rf build\nWould you like to run the following command?") == L10n.tr("Asks before it runs a command"))
        #expect(say("Do you want to proceed?") == L10n.tr("Asks before it runs a command"))
        #expect(say("Do you want to make this edit to notes.md?") == L10n.tr("Asks before it changes a file"))
        #expect(say("Do you trust the files in this folder?") == L10n.tr("Asks if it may work in this folder"))
        #expect(say("Paste the code", signIn: true) == L10n.tr("Needs you to sign in"))
        #expect(say(String(repeating: "a very long line ", count: 20) + "?") == L10n.tr("Is asking you something"))
    }

    @Test func everyOtherNeedHasASentenceAndAnAction() {
        let choice = ChatStanding(ChatFacts(need: .card(.choice, title: "Which **matters** more to you?", since: now)))
        #expect(choice.sentence == "Which matters more to you?" && choice.action == .answer && choice.since == now)
        #expect(ChatStanding(ChatFacts(need: .card(.message, title: "Launch update", since: now))).action == .lookFirst)
        #expect(ChatStanding(ChatFacts(need: .sleep(names: "Fern"))).sentence.contains("Fern"))
        let stopped = ChatStanding(ChatFacts(need: .unfinished(detail: "Not sent", since: nil), lastDate: now))
        #expect(stopped.sentence == "Not sent" && stopped.since == now && stopped.action == .lookFirst)
        for kind in OpenCard.Kind.allCases { #expect(ChatStanding(ChatFacts(need: .card(kind, title: "", since: now))).sentence.isEmpty == false) }
    }

    @Test func workingFinishedAndRestingSayWhatHappens() {
        let works = ChatStanding(ChatFacts(works: true, unread: true, workingLine: "Reading the offers", workingSince: now, draft: "later", lastLine: "old"))
        #expect(works == ChatStanding(ChatFacts(works: true, workingLine: "Reading the offers", workingSince: now)))
        #expect(works.place == .working && works.sentence == "Reading the offers" && works.action == nil)
        #expect(ChatStanding(ChatFacts(works: true, workingLine: "Working… · Reading a file · notes.md")).sentence == "Reading a file · notes.md")
        #expect(ChatStanding(ChatFacts(works: true)).sentence == L10n.tr("Working"))
        #expect(ChatStanding(ChatFacts(unread: true, lastLine: "Found three hotels", lastDate: now)).sentence == "Found three hotels")
        #expect(ChatStanding(ChatFacts(draft: "  Hello ", lastLine: "old")).sentence == L10n.tr("Draft: %@", "Hello"))
    }

    // MARK: Order

    private func entries(_ pairs: [(UUID, ListPlace)]) -> [ListOrder.Entry] { pairs.map { .init(id: $0.0, place: $0.1) } }

    @Test func theOrderInsideAPlaceNeverChangesByItself() {
        let a = UUID(), b = UUID(), c = UUID(), d = UUID()
        var order = ListOrder()
        order.take(entries([(a, .resting), (b, .resting), (c, .resting), (d, .working)]))
        #expect(order.rows[.resting] == [a, b, c])
        // New messages change the order of the input, not of the list.
        order.take(entries([(c, .resting), (d, .working), (b, .resting), (a, .resting)]))
        #expect(order.rows[.resting] == [a, b, c])
        // A chat that arrives stands first; the others keep their order.
        order.take(entries([(c, .resting), (d, .resting), (b, .needsYou), (a, .resting)]))
        #expect(order.rows[.resting] == [d, a, c] && order.rows[.needsYou] == [b] && order.rows[.working] == [])
        order.take(entries([(c, .resting), (d, .resting), (b, .resting), (a, .resting)]))
        #expect(order.rows[.resting] == [b, d, a, c])
    }

    @Test func rowsStayWhereTheyAreWhileThePointerMoves() {
        let a = UUID(), b = UUID(), c = UUID(), arranger = SidebarArranger()
        let before = entries([(a, .resting), (b, .working), (c, .resting)]), after = entries([(a, .needsYou), (b, .resting), (c, .resting)])
        #expect(arranger.arrange(before, at: now).rows[.resting] == [a, c])
        arranger.pointerMoved(at: now)
        #expect(arranger.arrange(after, at: now.addingTimeInterval(0.5)).rows[.working] == [b])
        #expect(arranger.arrange(after, at: now.addingTimeInterval(0.9)).rows[.needsYou] == [])
        // A chat that was deleted leaves at once.
        #expect(arranger.arrange(entries([(a, .needsYou), (b, .resting)]), at: now.addingTimeInterval(0.9)).rows[.resting] == [a])
        // The pointer has rested, or left the list.
        let settled = arranger.arrange(after, at: now.addingTimeInterval(1.1))
        #expect(settled.rows[.needsYou] == [a] && settled.rows[.resting] == [b, c])
        arranger.pointerMoved(at: now.addingTimeInterval(2))
        _ = arranger.arrange(before, at: now.addingTimeInterval(2.1))
        let releases = arranger.releases
        arranger.pointerLeft()
        #expect(arranger.releases == releases + 1)
        #expect(arranger.arrange(before, at: now.addingTimeInterval(2.2)).rows[.working] == [b])
    }

    // MARK: Pins, folders and what the keyboard reaches

    @Test func everythingOfTheOldListIsStillReachable() {
        let ids = (0..<7).map { _ in UUID() }
        var organisation = SidebarOrganisation()
        let garden = organisation.createSection(named: "Garden")!, empty = organisation.createSection(named: "Later")!
        for id in [ids[2], ids[3], ids[4]] { organisation.moveChat(id, toSection: garden) }
        organisation.pin(ids[5]); organisation.pin(ids[3])
        var order = ListOrder()
        order.take(entries([(ids[0], .resting), (ids[1], .needsYou), (ids[2], .working), (ids[3], .resting), (ids[4], .resting), (ids[5], .resting), (ids[6], .finished)]))
        var plan = SidebarPlan(order: order, organisation: organisation)
        #expect(plan[.resting] == [ids[5], ids[3], ids[0]], "Pinned chats stand first in their place, in the order in which they were pinned")
        #expect(plan.folders.map(\.name) == ["Garden", "Later"] && plan.folders[0].chats == [ids[4]] && plan.folders[0].members == 3)
        #expect(plan[.working] == [ids[2]], "A chat that works stands with the others that work, not in its folder")
        #expect(Set(plan.visible) == Set(ids) && plan.visible.count == ids.count, "Every chat is in the list exactly once")
        #expect(plan.visible.first == ids[1])
        // Folded rows are skipped by the keyboard; what needs the person is never folded away.
        organisation.setCollapsed(garden, true); organisation.setCollapsed(nil, true)
        plan = SidebarPlan(order: order, organisation: organisation)
        #expect(plan.visible == [ids[1], ids[2], ids[6]])
        #expect(plan.folders[1].id == empty && plan.folders[1].members == 0)
        order.take(entries(ids.map { ($0, .needsYou) }))
        #expect(SidebarPlan(order: order, organisation: organisation).visible.count == ids.count)
    }

    @Test func numbersOpenTheChatsThatAreVisible() throws {
        let store = AppStore(storeURL: scratchURL(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = false
        PreviewTeam.fill(store, count: 40)
        #expect(store.bots.count == 40)
        let plan = store.sidebarPlan
        #expect(plan.visible.count == 40)
        let names = Dictionary(store.bots.map { ($0.id, $0.name) }) { first, _ in first }
        #expect(plan[.needsYou].compactMap { names[$0] }.sorted() == ["Mira", "Quill"])
        #expect(plan[.working].compactMap { names[$0] }.contains("Patch") && plan[.finished].compactMap { names[$0] }.contains("Scout"))
        for number in 1...9 { #expect(store.visibleChat(number: number)?.id == plan.visible[number - 1]) }
        #expect(store.visibleChat(number: 41) == nil)
        for tab in AppCommand.allCases where tab.infoTab != nil { #expect(tab.modifiers.contains(.option), "⌘1 to ⌘9 belong to the chats") }
        // Answered: the bot leaves the first group.
        let quill = try #require(store.bots.first)
        store.herdrPrompts[quill.id] = nil
        #expect(store.sidebarPlan[.needsYou].contains(quill.id) == false)
    }

    @Test func timesAreShort() {
        let english = Locale(identifier: "en")
        func text(_ seconds: Double) -> String { ListTime.text(now.addingTimeInterval(-seconds), now: now, locale: english) }
        #expect(text(5) == L10n.tr("now") && text(-60) == L10n.tr("now"))
        #expect(text(720) == "12 min" && text(7300) == "2h" && text(3 * 86_400 + 5) == "3d")
    }

    // MARK: Return

    @Test func returnInAnEmptyMessageBoxAnswersNothing() {
        // Keys that reach a question from the message box: only Command-Return, and only what is already marked.
        #expect(ChatChoiceKey.route(character: "\r", keyCode: 36, optionCount: 3, typing: true) == nil)
        var pressed: [ChatChoiceKey] = []
        #expect(ChatChoiceKeys.answer(optionCount: 3) { pressed.append($0); return $0 != .submit })
        #expect(pressed == [.submit, .move(1)], "Nothing marked: the first press marks, it sends nothing")
        pressed = []
        #expect(ChatChoiceKeys.answer(optionCount: 3) { pressed.append($0); return true })
        #expect(pressed == [.submit])
        #expect(!ChatChoiceKeys.answer(optionCount: 0) { _ in true })
        let empty = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false, canStop: false, stopping: false, canSteer: false, hasContent: false, reading: false)
        #expect(!empty.canSubmit)
    }

    @Test func wakingUpReplacesReadyAfterDeliveryAndNeverGetsStuck() {
        let store = AppStore(storeURL: scratchURL(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = false
        let bot = Bot(name: "Quill", backend: .herdr)
        let other = Bot(name: "Fern", backend: .herdr)
        store.bots = [bot, other]
        let server = store.herdrServer(for: bot)

        // Pure standing copy checks
        #expect(ChatStanding(ChatFacts()).status(of: "Quill", sleeping: false, waking: false) == L10n.tr("%@ is ready", "Quill"))
        #expect(ChatStanding(ChatFacts()).status(of: "Quill", sleeping: false, waking: true) == L10n.tr("Waking up…"))
        #expect(ChatStanding(ChatFacts()).status(of: "Quill", sleeping: true, waking: true) == L10n.tr("Waking up…"))
        #expect(ChatStanding(ChatFacts(works: true, workingLine: "Running a tool")).status(of: "Quill", sleeping: false, waking: true) == "Running a tool")

        // Queued (cancellable): NOT waking yet.
        let user = ChatMessage(role: .user, content: "hi", createdAt: now, metadata: [AppStore.herdrTaskIDKey: "\(server.id):10", HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue])
        bot.messages = [user]
        let pendingStatus = HerdrClient.TaskStatus(
            bot: bot.id.uuidString.lowercased(), clientId: user.id.uuidString, taskId: 10,
            revision: "r1", state: "received", text: "Message received.", final: false,
            delivery: "pending", cancellable: true, waking: false, deliveredMs: nil
        )
        user.projectWorkspaceStatus(pendingStatus, task: 10, bot: bot.id, server: server.id, started: .now)
        #expect(!store.isWakingUp(bot, now: now.addingTimeInterval(2)))
        #expect(!store.isWakingUp(other, now: now.addingTimeInterval(2)))

        // Delivered (non-cancellable) awaiting turn: waking == true (bot switch isolated).
        let wakingStatus = HerdrClient.TaskStatus(
            bot: bot.id.uuidString.lowercased(), clientId: user.id.uuidString, taskId: 10,
            revision: "r1", state: "received", text: "Message received.", final: false,
            delivery: "sent", cancellable: false, waking: true, deliveredMs: Int64(now.timeIntervalSince1970 * 1000)
        )
        user.projectWorkspaceStatus(wakingStatus, task: 10, bot: bot.id, server: server.id, started: .now)
        #expect(store.isWakingUp(bot, now: now.addingTimeInterval(5)))
        #expect(!store.isWakingUp(other, now: now.addingTimeInterval(5)))

        // Timeout safety bound: never stuck forever.
        #expect(!store.isWakingUp(bot, now: now.addingTimeInterval(ChatStanding.wakingTimeout + 1)))

        // Fast reply skipping working clears waking immediately.
        let reply = ChatMessage(role: .assistant, content: "Done!", createdAt: now.addingTimeInterval(3), turnState: .finished)
        bot.messages.append(reply)
        #expect(!store.isWakingUp(bot, now: now.addingTimeInterval(4)))

        // Error / stop / abort recovery clears waking.
        bot.messages = [user]
        user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.failed.rawValue
        #expect(!store.isWakingUp(bot, now: now.addingTimeInterval(5)))

        // Multiple messages: newer queued message behind waking or newer delivered message.
        user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.sent.rawValue
        let second = ChatMessage(role: .user, content: "follow-up", createdAt: now.addingTimeInterval(1), metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue])
        bot.messages.append(second)
        #expect(!store.isWakingUp(bot, now: now.addingTimeInterval(5)))
        second.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.sent.rawValue
        #expect(store.isWakingUp(bot, now: now.addingTimeInterval(5)))
        store.herdrStoppingBots.insert(bot.id)
        #expect(!store.isWakingUp(bot, now: now.addingTimeInterval(5)))
    }

    @Test func aBotAtWorkOnTheNewestMessageIsNeverShownAsReady() {
        let store = AppStore(storeURL: scratchURL(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = false
        let bot = Bot(name: "Quill", backend: .herdr), other = Bot(name: "Fern", backend: .herdr)
        store.bots = [bot, other]
        store.herdrReadiness = [bot.id: .ready, other.id: .ready]
        let user = ChatMessage(role: .user, content: "hi", createdAt: now, metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.sent.rawValue])
        bot.messages = [user]
        func project(_ state: String, final: Bool = false) {
            user.workspaceStatus = HerdrClient.TaskStatus(
                bot: bot.id.uuidString.lowercased(), clientId: user.id.uuidString, taskId: 10, revision: "r1", state: state,
                text: "Working on your message.", final: final, delivery: "sent", cancellable: false, waking: false, deliveredMs: 1
            )
        }

        // Core shows the bot idle, and the message says "Working on your message.": the message box and the header agree with it.
        project("working")
        #expect(!store.isWorking(bot) && !store.isWakingUp(bot) && !store.isDeliveryPending(bot))
        #expect(store.isAtNewestMessage(bot) && store.headerReadiness(for: bot) == nil)
        #expect(!store.isAtNewestMessage(other) && store.headerReadiness(for: other) == .ready)
        let resting = ChatStanding(ChatFacts())
        #expect(resting.status(of: "Quill", sleeping: false, atMessage: true) == L10n.tr("Working"))
        #expect(resting.status(of: "Quill", sleeping: true, atMessage: true) == L10n.tr("Working"))
        #expect(resting.status(of: "Quill", sleeping: false, queued: true, atMessage: true) == L10n.tr("Message queued…"))
        #expect(ChatStanding(ChatFacts(works: true, workingLine: "Running a tool")).status(of: "Quill", sleeping: false, atMessage: true) == "Running a tool")

        // The answer, a stop, or the workspace letting go of the message ends it.
        project("working", final: true)
        #expect(!store.isAtNewestMessage(bot))
        project("working")
        store.herdrStoppingBots.insert(bot.id)
        #expect(!store.isAtNewestMessage(bot))
        store.herdrStoppingBots.remove(bot.id)
        user.workspaceStatus = nil
        #expect(!store.isAtNewestMessage(bot) && !store.isDeliveryPending(bot))
        project("working")
        bot.messages.append(ChatMessage(role: .assistant, content: "Done!", createdAt: now.addingTimeInterval(3), turnState: .finished))
        #expect(!store.isAtNewestMessage(bot) && store.headerReadiness(for: bot) == .ready)
    }

    @Test func aQueuedMessageIsNeverShownAsReady() {
        let store = AppStore(storeURL: scratchURL(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = false
        let bot = Bot(name: "Quill", backend: .herdr), other = Bot(name: "Fern", backend: .herdr)
        store.bots = [bot, other]
        let server = store.herdrServer(for: bot)
        store.herdrReadiness = [bot.id: .ready, other.id: .ready]
        #expect(!store.isDeliveryPending(bot) && store.headerReadiness(for: bot) == .ready)

        // The message box says the same as the header; waking and work come first.
        let queued = L10n.tr("Message queued…"), resting = ChatStanding(ChatFacts())
        #expect(HerdrAgentReadiness.queued.word == queued)
        #expect(resting.status(of: "Quill", sleeping: false, queued: true) == queued)
        #expect(resting.status(of: "Quill", sleeping: true, queued: true) == queued)
        #expect(resting.status(of: "Quill", sleeping: false, waking: true, queued: true) == L10n.tr("Waking up…"))
        #expect(ChatStanding(ChatFacts(works: true, workingLine: "Running a tool")).status(of: "Quill", sleeping: false, queued: true) == "Running a tool")

        // "Message received." from the send itself, before any roster.
        let user = ChatMessage(role: .user, content: "hi", createdAt: now, metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue])
        user.workspaceLine = "Message received."
        user.confirmWorkspaceTask(10, server: server.id)
        let placeholder = ChatMessage(role: .assistant, content: "", createdAt: now, metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
        placeholder.checkingSavedReply = true
        bot.messages = [user, placeholder]
        #expect(store.isDeliveryPending(bot) && store.headerReadiness(for: bot) == .queued)
        #expect(!store.isDeliveryPending(other) && store.headerReadiness(for: other) == .ready)
        store.herdrReadiness[bot.id] = nil
        #expect(store.headerReadiness(for: bot) == .queued, "also before the bot has an agent")
        store.herdrReadiness[bot.id] = .starting(program: "Codex")
        #expect(store.headerReadiness(for: bot) == .starting(program: "Codex"))
        store.herdrReadiness[bot.id] = .ready

        // What the server says about the task decides from here on.
        func project(_ state: String, delivery: String?, cancellable: Bool?, waking: Bool?, deliveredMs: Int64? = nil) {
            user.workspaceStatus = HerdrClient.TaskStatus(
                bot: bot.id.uuidString.lowercased(), clientId: user.id.uuidString, taskId: 10, revision: "r1", state: state,
                text: "Message received.", final: false, delivery: delivery, cancellable: cancellable, waking: waking, deliveredMs: deliveredMs
            )
        }
        project("received", delivery: "pending", cancellable: true, waking: false)
        #expect(store.headerReadiness(for: bot) == .queued)
        project("queued_behind_active_work", delivery: "pending", cancellable: true, waking: false)
        #expect(store.headerReadiness(for: bot) == .queued)
        project("received", delivery: nil, cancellable: nil, waking: nil)
        #expect(store.headerReadiness(for: bot) == .queued, "an older server says only that it has the message")
        project("received", delivery: "sent", cancellable: false, waking: true, deliveredMs: Int64(Date.now.timeIntervalSince1970 * 1000))
        #expect(!store.isDeliveryPending(bot) && store.isWakingUp(bot) && store.headerReadiness(for: bot) == nil)
        project("received", delivery: "sent", cancellable: false, waking: false, deliveredMs: 1)
        #expect(store.headerReadiness(for: bot) == .ready, "delivered long ago: it never stays queued")
        #expect(!store.isAtNewestMessage(bot))

        // A message held on this Mac waits as well.
        user.workspaceStatus = nil
        user.metadata = [TurnWaitCopy.key: "waiting"]
        #expect(store.isDeliveryPending(bot))
        #expect(store.headerReadiness(for: bot) == .queued)
        // Already delivered while the wait mark is still there: waking comes first, as on the message box.
        user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.sent.rawValue
        #expect(store.isDeliveryPending(bot) && store.isWakingUp(bot) && store.headerReadiness(for: bot) == nil)

        // An answer, a stop or a failed send ends it; an old message without delivery state never was queued.
        user.metadata = [HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue]
        bot.messages.append(ChatMessage(role: .assistant, content: "Done!", createdAt: now.addingTimeInterval(3), turnState: .finished))
        #expect(!store.isDeliveryPending(bot))
        bot.messages = [user]
        store.herdrStoppingBots.insert(bot.id)
        #expect(!store.isDeliveryPending(bot))
        store.herdrStoppingBots.remove(bot.id)
        user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.failed.rawValue
        #expect(!store.isDeliveryPending(bot))
        bot.messages = [ChatMessage(role: .user, content: "old", createdAt: now)]
        #expect(!store.isDeliveryPending(bot) && store.headerReadiness(for: bot) == .ready)
    }

    private func scratchURL() -> URL { FileManager.default.temporaryDirectory.appending(path: "standing-\(UUID().uuidString)/store.json") }
}

/// Every text colour on every surface it stands on, for every bot colour, in both themes.
@Suite struct ContrastTests {
    private let least = 4.5

    @Test(arguments: [false, true]) func textReadsOnEverySurface(dark: Bool) {
        func rgb(_ pair: Palette.Pair) -> RGB { Palette.rgb(pair, dark: dark) }
        let surfaces: [Palette.Pair] = [Palette.sidebar, Palette.chat, Palette.panel, Palette.card, Palette.raised, Palette.selection, Palette.userBubble]
        for surface in surfaces {
            for ink in [Palette.text, Palette.secondaryText, Palette.quietText, FactChipTone.failure.tint, FactChipTone.good.tint] {
                // On a chosen neutral row the app writes second text instead of quiet text.
                if surface == Palette.selection, ink == Palette.quietText { continue }
                let ratio = rgb(ink).contrast(with: rgb(surface))
                #expect(ratio >= least, "\(String(ink.light, radix: 16)) on \(String(surface.light, radix: 16)), dark \(dark): \(ratio)")
            }
        }
        #expect(rgb(Palette.onMain).contrast(with: rgb(Palette.main)) >= least)
    }

    @Test(arguments: AvatarColour.allCases, [false, true]) func everyBotColourReads(colour: AvatarColour, dark: Bool) {
        let pair = BotTint.pair(colour.swatch(dark: dark), dark: dark)
        func rgb(_ pair: Palette.Pair) -> RGB { Palette.rgb(pair, dark: dark) }
        let words = pair.wash(BotTintPair.words(dark: dark), on: rgb(Palette.chat), dark: dark)
        let row = pair.wash(BotTintPair.row(dark: dark), on: rgb(Palette.sidebar), dark: dark)
        let card = pair.wash(0.10, on: rgb(Palette.raised), dark: dark)
        for ink in [Palette.text, Palette.secondaryText] {
            for surface in [words, row, card] { #expect(rgb(ink).contrast(with: surface) >= least, "\(colour) dark \(dark): \(rgb(ink).contrast(with: surface))") }
        }
        #expect(rgb(Palette.onMain).contrast(with: pair.send(dark: dark)) >= least)
        #expect(pair.ink.contrast(with: BotTintPair.cardSurface(fill: pair.fill, on: rgb(Palette.chat))) >= least)
    }
}

/// The pose is the state, a working bot keeps hopping, and one finished step is one hop.
@MainActor @Suite struct BotPoseTests {
    @Test func thePoseIsTheState() {
        #expect(AvatarPose.of(isWaiting: true, isWorking: true, isAsleep: true) == .needsYou)
        #expect(AvatarPose.of(isWaiting: false, isWorking: true, isAsleep: true) == .working)
        #expect(AvatarPose.of(isWaiting: false, isWorking: false, isAsleep: true) == .asleep)
        #expect(AvatarPose.of(isWaiting: false, isWorking: false, isAsleep: false) == .resting)
        #expect(AvatarPose.working.facing(.right) == .down && AvatarPose.needsYou.facing(.right) == .forward && AvatarPose.resting.facing(.right) == .right)
    }

    @Test func onlyAWorkingBotKeepsHopping() {
        for mode in AvatarMotionMode.allCases {
            let playback = AvatarMotion.playback(mode: mode, context: .list, calm: false, hops: 3)
            #expect(playback.jump.every == 0, "\(mode) jumps by itself")
            #expect((playback.state == .working) == (mode == .working), "The kit's working state hops for as long as it lasts")
            #expect(playback.reaction == 3, "A change of mode must not look like a new hop")
            #expect(playback.jump.spin == (mode == .celebrating ? 1 : 0), "Only the end of a job turns")
        }
        #expect(AvatarMotion.playback(mode: .asleep, context: .list, calm: false).state == .sleeping)
        #expect(AvatarMotion.playback(mode: .working, context: .list, calm: true, hops: 3).reaction == 0)
    }

    @Test func oneFinishedStepIsOneHop() {
        let reactions = AvatarReactions.shared, bot = UUID(), other = UUID()
        let before = reactions.steps(of: bot).finished
        reactions.stepFinished(bot)
        #expect(reactions.steps(of: bot).finished == before + 1 && reactions.steps(of: other).finished == 0)
    }

    @Test func aSleepingBotWakesUnderThePointerAndStaysStillWithReduceMotion() {
        func mode(hovered: Bool, reduced: Bool = false) -> AvatarMotionMode {
            AvatarMotion.resolve(context: .list, isWorking: false, isHovered: hovered, reduceMotion: reduced, preference: .byContext, isAsleep: true)
        }
        #expect(mode(hovered: false) == .asleep && mode(hovered: true) == .hovered && mode(hovered: false, reduced: true) == .still)
    }
}
