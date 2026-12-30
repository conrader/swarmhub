import Foundation
import Testing
@testable import AgentApp

// One main bot per Herdr server creates bots; every other bot asks it, and the app passes the request and the answer on.

/// A Herdr agent that answers from a script: what it is sent decides what it replies.
private struct ScriptedHerdrBackend: AgentBackend {
    let kind = BackendKind.herdr
    let reply: @Sendable (String) -> String
    func send(_ request: AgentRequest) async throws -> AsyncThrowingStream<AgentEvent, Error> {
        let text = request.messages.last { $0.role == "user" }?.content ?? ""
        return AsyncThrowingStream { continuation in
            continuation.yield(.replace(reply(text))); continuation.yield(.completed); continuation.finish()
        }
    }
    func cancel(sessionID: String) async throws -> StopOutcome { .noActiveRun }
    func testConnection() async throws -> String { "Scripted" }
}

private func block(_ json: String) -> String { "```swarmhub\n\(json)\n```" }

/// Boppy asks for the bot its person names, and (wrongly) asks again in every reply to a passed-on message.
/// Jarvis, the main bot, creates "Legal" itself, leaves "Payments" to the person, refuses "Servers", and only talks about "Chat".
@MainActor private func relayStore() -> (store: AppStore, jarvis: Bot, boppy: Bot) {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { bot in
        if bot.name == "Jarvis" {
            return ScriptedHerdrBackend { text in
                if text.contains("\"Legal\"") { return "Makes sense.\n\n" + block(#"{"op":"create_bot","decision":"decided","name":"Legal","instructions":"You review contracts."}"#) }
                if text.contains("\"Payments\"") { return "The person should decide.\n\n" + block(#"{"op":"create_bot","decision":"ask","name":"Payments","instructions":"You pay invoices."}"#) }
                if text.contains("\"Servers\"") { return "No.\n\n" + block(#"{"op":"decline_bot","name":"Servers","reason":"Infra already does this."}"#) }
                return "Let us talk about it first."
            }
        }
        return ScriptedHerdrBackend { text in
            if text.hasPrefix("[") { return "Understood.\n\n" + block(#"{"op":"request_bot","name":"Again","purpose":"A request that must not be passed on."}"#) }
            let name = text.components(separatedBy: " ").last ?? "Legal"
            return "I asked.\n\n" + block("{\"op\":\"request_bot\",\"name\":\"\(name)\",\"purpose\":\"Needed for \(name.lowercased()) work.\"}")
        }
    }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.saveHerdrServer(store.herdrServers[0], token: "t")
    let jarvis = Bot(name: "Jarvis", backend: .herdr), boppy = Bot(name: "Boppy", backend: .herdr)
    store.bots = [jarvis, boppy]
    store.setCanManageBots(jarvis, true)
    return (store, jarvis, boppy)
}

@MainActor private func ask(_ store: AppStore, _ bot: Bot, for name: String) {
    #expect(store.send(text: "Get a bot called \(name)", bot: bot, conversation: bot, replyToID: nil))
}

@MainActor private func passedOn(_ bot: Bot, _ kind: String) -> [ChatMessage] { bot.messages.filter { $0.role == .user && $0.metadata[HerdrBotRelay.Key.kind] == kind } }
@MainActor private func lines(_ bot: Bot) -> [String] { bot.messages.filter { $0.role == .system }.map(\.content) }
@MainActor private func answered(_ bot: Bot, _ message: ChatMessage?) -> Bool {
    guard let message, let index = bot.messages.firstIndex(where: { $0 === message }) else { return false }
    return bot.messages[index...].contains { $0.role == .assistant && !$0.isStreaming && !$0.content.isEmpty }
}

@MainActor @Test func theBlocksOfTheRelayAreReadFromReplies() {
    let asks = HerdrBotAsk.asks(in: "I asked.\n\n" + block(#"[{"op":"request_bot","name":" Legal ","purpose":"Reviews contracts."},{"op":"request_bot","name":"legal"},{"op":"request_bot","name":""},{"op":"create_bot","name":"X"}]"#))
    #expect(asks == [HerdrBotAsk(name: "Legal", purpose: "Reviews contracts.")] && HerdrBotAsk.asks(in: "```swarmhub\n{\"op\":\"request_bot\",\"name\":\"Half\"").isEmpty)
    let decisions = HerdrBotRequest.requests(in: block(#"[{"op":"create_bot","decision":"Decided","name":"A"},{"op":"create_bot","decision":"ask","name":"B"},{"op":"create_bot","name":"C"},{"op":"create_bot","decision":"yes","name":"D"}]"#))
    #expect(decisions.map(\.decided) == [true, false, false, false], "only the word decided creates without asking")
    #expect(HerdrBotDecline.declines(in: block(#"{"op":"decline_bot","name":"Legal","reason":"Counsel does this."}"#)) == [HerdrBotDecline(name: "Legal", reason: "Counsel does this.")])
    let request = HerdrBotRelay.request(from: "Boppy", asks[0])
    #expect(request.hasPrefix("[Request from the bot Boppy, passed on by SwarmHub]") && request.contains("Purpose: Reviews contracts.") && request.contains("create_bot block for \"Legal\"") && request.contains("decline_bot"))
    #expect(HerdrBotRequest.requests(in: request).isEmpty && HerdrBotAsk.asks(in: request).isEmpty, "the passed-on request is itself no request")
    let answer = HerdrBotRelay.answer(from: "Jarvis", [.created("Legal"), .declined("Tax", reason: "Not now.")])
    #expect(answer.hasPrefix("[Answer from the main bot Jarvis, passed on by SwarmHub]") && answer.contains("\"Legal\" you asked for now exists") && answer.contains("declined your request for a bot named \"Tax\": Not now.") && answer.hasSuffix(HerdrBotRelay.noReply))
    #expect(HerdrBotRelay.decision(.dismissed("Tax"), main: "Jarvis").hasPrefix("[From SwarmHub]") && HerdrBotRelay.noMain(asks[0]).contains("no main bot"))
    #expect(HerdrBotRelay.verdicts(in: "I would rather not.", visible: "I would rather not.").words == "I would rather not.")
    #expect(HerdrBotRelay.mayAsk(replyingTo: [:]) && !HerdrBotRelay.mayAsk(replyingTo: [HerdrBotRelay.Key.kind: HerdrBotRelay.outcome]))
    #expect(HerdrBotRelay.allowed([100, 990, 995], limit: 3, now: 1_000) && !HerdrBotRelay.allowed([500, 990, 995], limit: 3, now: 1_000) && HerdrBotRelay.allowed([500, 990, 995], limit: 3, now: 1_101))
    // Each note carries its own valid example and the phrase that shows an agent has read it.
    let main = AppStore.herdrCreationNote, other = HerdrBotAsk.note(main: "Jarvis")
    #expect(main.contains(HerdrBotRequest.marker) && HerdrBotRequest.requests(in: main).first?.decided == true && main.contains(HerdrBotRelay.requestLead) && main.contains(HerdrBotDecline.op))
    #expect(AppStore.herdrCreationNoteAsking.contains("confirm every new bot") && AppStore.herdrCreationNoteAsking.contains(HerdrBotRequest.marker))
    #expect(HerdrBotAsk.asks(in: other).map(\.name) == ["Research"] && other.contains(HerdrBotAsk.marker) && other.contains("the main bot, Jarvis,") && other.utf8.count < 1_100)
    #expect(main.utf8.count + HerdrHelperNote.text.utf8.count + 2 <= HerdrClient.notesBytes, "the main bot's notes fit their own room")
}

/// There is one main bot per server: making another bot the main bot takes the role from the first, on that server only.
@MainActor @Test func eachServerHasOneMainBot() throws {
    let (store, jarvis, boppy) = relayStore()
    let box = HerdrServer(id: "box1", name: "Box", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "box.example.com")
    store.addLegacyHerdrServer(box, token: "t")
    let far = Bot(name: "Far", backend: .herdr); store.bots.append(far); store.setHerdrServer("box1", for: far)
    #expect(store.herdrMainBot(on: store.herdrServers[0]) === jarvis && store.herdrMainBot(on: box) == nil && store.createsHerdrBots(jarvis) && !store.createsHerdrBots(boppy))
    // Only a server's main bot wears the star; a sample agent with the flag does not.
    let manager = Bot(name: "Old", backend: .mock); manager.canManageBots = true; store.bots.append(manager)
    #expect(store.herdrMainBotLabel(jarvis) == "Main bot of This Mac" && store.herdrMainBotLabel(boppy) == nil && store.herdrMainBotLabel(far) == nil && store.herdrMainBotLabel(manager) == nil)
    store.setCanManageBots(far, true)
    #expect(store.herdrMainBot(on: box) === far && store.herdrMainBot(on: store.herdrServers[0]) === jarvis, "another server keeps its own")
    #expect(store.herdrMainBotLabel(far) == "Main bot of Box" && store.herdrMainBotLabel(jarvis) == "Main bot of This Mac", "each server's main bot has its star")
    store.setCanManageBots(boppy, true)
    #expect(store.herdrMainBot(on: store.herdrServers[0]) === boppy && !jarvis.canManageBots && far.canManageBots, "the role moves; it is never held twice")
    #expect(store.herdrMainBotLabel(jarvis) == nil && store.herdrMainBotLabel(boppy) == "Main bot of This Mac")
    #expect(store.herdrMainBotLabel(far) == "Main bot of Box")
    let nowMain = try store.herdrBackend(for: boppy), noLonger = try store.herdrBackend(for: jarvis)
    #expect(nowMain.creationNote == AppStore.herdrCreationNote && nowMain.askNote == nil && noLonger.creationNote == nil && noLonger.askNote == HerdrBotAsk.note(main: "Boppy"))
    store.setHerdrAsksFirst(true, for: boppy)
    #expect(try store.herdrBackend(for: boppy).creationNote == AppStore.herdrCreationNoteAsking)
    #expect(BotEditorAdvancedSection.mainBotCaption(bot: "Boppy", isMain: true, main: "Jarvis", server: "This Mac").contains("takes this role from Jarvis"))
    #expect(BotEditorAdvancedSection.mainBotCaption(bot: "Boppy", isMain: false, main: "Jarvis", server: "This Mac").contains("Jarvis is the main bot") && BotEditorAdvancedSection.mainBotCaption(bot: "Boppy", isMain: false, main: nil, server: "This Mac").contains("has no main bot yet"))
}

@MainActor @Test(arguments: [false, true])
func removingAServerLeavesOneBotWithTheStarAndCreationActions(rehomedFirst: Bool) throws {
    let (store, jarvis, boppy) = relayStore()
    let local = store.herdrServers[0]
    let box = HerdrServer(id: "box", name: "Box", kind: .address, address: HerdrServer.loopback(port: 8788))
    store.addLegacyHerdrServer(box, token: "t")
    let studio = HerdrServer(id: "studio", name: "Studio", kind: .address, address: HerdrServer.loopback(port: 8789))
    store.addLegacyHerdrServer(studio, token: "t")
    let far = Bot(name: "Far", backend: .herdr)
    store.bots.append(far)
    store.setHerdrServer(studio.id, for: far)
    store.setCanManageBots(far, true)
    store.setHerdrServer(box.id, for: boppy)
    store.setCanManageBots(boppy, true)
    store.setHerdrModel("own-model", for: boppy)
    store.setHerdrAsksFirst(true, for: boppy)
    boppy.messages = [ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Research"}"#))]
    let pending = try #require(store.pendingHerdrBots(for: boppy).first)
    #expect(store.herdrMainBotLabel(boppy) == "Main bot of Box" && store.createsHerdrBots(jarvis))

    let archive = Bot(name: "Archive", backend: .herdr)
    archive.archivedMembers = ["Old bot"]
    archive.canManageBots = true
    if rehomedFirst { store.bots.reverse() }
    store.bots.insert(archive, at: 0)
    store.removeHerdrServer(box)
    #expect(jarvis.canManageBots && !boppy.canManageBots)
    let saved = try StoreFile.decode(Data(contentsOf: store.fileURL))
    #expect(saved.bots.first { $0.id == boppy.id }?.canManageBots == false)
    #expect(store.herdrMainBot(on: local) === jarvis)
    #expect(store.herdrMainBot(on: studio) === far)
    #expect(store.herdrMainBotLabel(archive) == nil && !store.createsHerdrBots(archive))
    #expect(store.herdrMainBotLabel(jarvis) == "Main bot of This Mac")
    #expect(store.herdrMainBotLabel(boppy) == nil && !store.createsHerdrBots(boppy))
    #expect(store.setupHerdrBots(on: local).filter(\.isMain).map(\.id) == [jarvis.id])
    let backend = try store.herdrBackend(for: boppy)
    #expect(backend.creationNote == nil && backend.askNote == HerdrBotAsk.note(main: jarvis.name))
    #expect(store.pendingHerdrBots(for: boppy).isEmpty)
    #expect(store.createHerdrBot(pending, manager: boppy) == nil)

    var fields = BotEditorFields(bot: boppy, store: store)
    #expect(!fields.canManage)
    try fields.apply(to: boppy, store: store, avatarTouched: false)
    #expect(!boppy.canManageBots && store.herdrMainBot(on: local) === jarvis)
    fields.canManage = true
    try fields.apply(to: boppy, store: store, avatarTouched: false)
    #expect(store.herdrMainBotLabel(jarvis) == nil && store.herdrMainBotLabel(boppy) == "Main bot of This Mac")
    #expect(try store.herdrBackend(for: boppy).creationNote == AppStore.herdrCreationNoteAsking)
    #expect(store.herdrModel(for: boppy) == "own-model")
    store.setCanManageBots(boppy, false)
    #expect(store.herdrMainBotLabel(boppy) == nil)
}

@MainActor @Test func removingTheFirstServerCarriesItsMainToAVacantServer() {
    let (store, jarvis, boppy) = relayStore()
    let local = store.herdrServers[0]
    let box = HerdrServer(id: "box", name: "Box", kind: .address, address: HerdrServer.loopback(port: 8788))
    store.addLegacyHerdrServer(box, token: "t")
    boppy.canManageBots = true
    let archive = Bot(name: "Archive", backend: .herdr)
    archive.archivedMembers = ["Old bot"]
    archive.canManageBots = true
    store.setHerdrServer(box.id, for: archive)
    store.bots.insert(archive, at: 0)

    store.removeHerdrServer(local)
    #expect(store.herdrMainBot(on: box) === jarvis)
    #expect(!boppy.canManageBots && !store.createsHerdrBots(archive))
}

@MainActor @Test(arguments: [false, true])
func vacatingASavedMainRoleLeavesItsServerWithoutAMain(deleteOwner: Bool) throws {
    let (original, jarvis, boppy) = relayStore()
    let local = original.herdrServers[0]
    let box = HerdrServer(id: "box", name: "Box", kind: .address, address: HerdrServer.loopback(port: 8788))
    original.addLegacyHerdrServer(box, token: "t")
    let far = Bot(name: "Far", backend: .herdr)
    original.bots.append(far)
    original.setHerdrServer(box.id, for: far)
    original.setCanManageBots(far, true)
    boppy.canManageBots = true
    try original.saveThrowing()

    let store = AppStore(storeURL: original.fileURL, autoStart: false, keyStore: original.keyStore, defaults: original.defaults)
    let owner = try #require(store.herdrMainBot(on: local))
    #expect(owner.id == jarvis.id)
    if deleteOwner {
        store.delete(owner)
        #expect(!store.bots.contains(owner))
    } else {
        var fields = BotEditorFields(bot: owner, store: store)
        fields.canManage = false
        try fields.apply(to: owner, store: store, avatarTouched: false)
    }
    let stale = try #require(store.bots.first { $0.id == boppy.id })
    #expect(store.herdrMainBot(on: local) == nil && store.herdrMainBotLabel(stale) == nil)
    #expect(store.herdrMainBot(on: box)?.id == far.id)
    let saved = try StoreFile.decode(Data(contentsOf: store.fileURL))
    #expect(saved.bots.filter(\.canManageBots).map(\.id) == [far.id])
}

/// A bot that is not the main bot asks; the main bot decides itself; the bot is created at once, the asking bot is
/// told, and its reply to that answer starts nothing new.
@MainActor @Test func aRequestIsPassedOnAndABotTheMainBotDecidedIsCreatedAtOnce() async throws {
    let (store, jarvis, boppy) = relayStore()
    boppy.canManageBots = true // A stale flag must still take the request through Jarvis.
    ask(store, boppy, for: "Legal")
    try await waitUntil { answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).first) && store.isIdle(boppy) && store.isIdle(jarvis) }
    let request = try #require(passedOn(jarvis, HerdrBotRelay.request).first)
    #expect(request.content.hasPrefix("[Request from the bot Boppy, passed on by SwarmHub]") && request.content.contains("Needed for legal work.") && store.herdrRelayCaption(request) == "Boppy asks for a new bot")
    let legal = try #require(store.bots.first { $0.name == "Legal" })
    #expect(legal.backend == .herdr && legal.persona == "You review contracts." && store.herdrServer(for: legal).id == store.herdrServer(for: jarvis).id)
    #expect(lines(jarvis).contains("Jarvis created Legal") && store.herdrUnaskedBots(of: jarvis) == [legal] && store.pendingHerdrBots(for: jarvis).isEmpty)
    #expect(lines(boppy).contains { $0.contains("asked for a bot named “Legal”") && $0.contains("passed on to Jarvis, the main bot") })
    let outcome = try #require(passedOn(boppy, HerdrBotRelay.outcome).first)
    #expect(outcome.content.hasPrefix("[Answer from the main bot Jarvis, passed on by SwarmHub]") && outcome.content.contains("\"Legal\" you asked for now exists") && store.herdrRelayCaption(outcome) != nil)
    // Boppy's reply to the answer asked for "Again": it is not passed on, so nothing loops.
    #expect(boppy.messages.last { $0.role == .assistant }?.content.contains("\"Again\"") == true)
    #expect(passedOn(jarvis, HerdrBotRelay.request).count == 1 && !store.bots.contains { $0.name == "Again" } && !lines(boppy).contains { $0.contains("Again") })
    // The person can remove what the main bot created, or keep it.
    store.keepHerdrBot(legal)
    #expect(store.herdrUnaskedBots(of: jarvis).isEmpty && store.bots.contains { $0 === legal })
    ask(store, boppy, for: "Legal")
    try await waitUntil { passedOn(boppy, HerdrBotRelay.outcome).count == 2 && answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).last) && store.isIdle(boppy) }
    #expect(passedOn(boppy, HerdrBotRelay.outcome).last?.content.contains("already exists on this server") == true && store.bots.filter { $0.name == "Legal" }.count == 1, "a name that is taken creates nothing")
}

@MainActor @Test func aBotTheMainBotCreatedCanBeRemoved() async throws {
    let (store, jarvis, boppy) = relayStore()
    ask(store, boppy, for: "Legal")
    try await waitUntil { store.bots.contains { $0.name == "Legal" } && answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).first) && store.isIdle(boppy) }
    let legal = try #require(store.herdrUnaskedBots(of: jarvis).first)
    store.removeHerdrBot(legal, createdBy: jarvis)
    #expect(!store.bots.contains { $0.name == "Legal" } && store.herdrUnaskedBots(of: jarvis).isEmpty && lines(jarvis).last == "You removed Legal, which Jarvis had created.")
}

/// "ask" leaves the bot to the person: the card shows who asked, the asking bot is told that it waits, and then what
/// the person decided. With "Ask me before creating bots" on, a decided bot waits too.
@MainActor @Test func aBotLeftToThePersonWaitsAndTheAskingBotHearsTheDecision() async throws {
    let (store, jarvis, boppy) = relayStore()
    ask(store, boppy, for: "Payments")
    try await waitUntil { answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).first) && store.isIdle(boppy) && store.isIdle(jarvis) }
    #expect(!store.bots.contains { $0.name == "Payments" } && passedOn(boppy, HerdrBotRelay.outcome).first?.content.contains("proposed the bot \"Payments\" to the person") == true)
    let pending = try #require(store.pendingHerdrBots(for: jarvis).first)
    #expect(pending.request.name == "Payments" && pending.askerID == boppy.id && !pending.request.decided)
    store.refuseHerdrBot(pending, manager: jarvis)
    try await waitUntil { passedOn(boppy, HerdrBotRelay.outcome).count == 2 && answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).last) && store.isIdle(boppy) }
    #expect(passedOn(boppy, HerdrBotRelay.outcome).last?.content.hasPrefix("[From SwarmHub]\nThe person dismissed the proposal for a bot named \"Payments\"") == true && store.pendingHerdrBots(for: jarvis).isEmpty)

    store.setHerdrAsksFirst(true, for: jarvis)
    ask(store, boppy, for: "Legal")
    try await waitUntil { passedOn(boppy, HerdrBotRelay.outcome).count == 3 && answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).last) && store.isIdle(boppy) && store.isIdle(jarvis) }
    #expect(!store.bots.contains { $0.name == "Legal" } && passedOn(boppy, HerdrBotRelay.outcome).last?.content.contains("proposed the bot \"Legal\"") == true, "the person confirms every bot: nothing is created yet")
    let waiting = try #require(store.pendingHerdrBots(for: jarvis).first { $0.request.name == "Legal" })
    #expect(waiting.request.decided && waiting.askerID == boppy.id)
    // Jarvis answers something else meanwhile: a request made for another bot stays on offer, because that bot waits.
    #expect(store.send(text: "What do you think of a bot named \"Chat\"?", bot: jarvis, conversation: jarvis, replyToID: nil))
    try await waitUntil { store.isIdle(jarvis) && jarvis.messages.last { $0.role == .assistant }?.content == "Let us talk about it first." }
    #expect(store.pendingHerdrBots(for: jarvis).map(\.request.name) == ["Legal"])
    let created = await store.acceptHerdrBot(waiting, manager: jarvis)
    try await waitUntil { passedOn(boppy, HerdrBotRelay.outcome).count == 4 && store.isIdle(boppy) }
    #expect(created?.name == "Legal" && store.herdrUnaskedBots(of: jarvis).isEmpty && passedOn(boppy, HerdrBotRelay.outcome).last?.content.contains("\"Legal\" you asked for now exists") == true)
}

@MainActor @Test func aRefusalGoesBackWithItsReasonAndWordsAloneGoBackAsWords() async throws {
    let (store, jarvis, boppy) = relayStore()
    ask(store, boppy, for: "Servers")
    try await waitUntil { answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).first) && store.isIdle(boppy) && store.isIdle(jarvis) }
    #expect(passedOn(boppy, HerdrBotRelay.outcome).first?.content.contains("Jarvis declined your request for a bot named \"Servers\": Infra already does this.") == true)
    #expect(store.bots.count == 2 && store.pendingHerdrBots(for: jarvis).isEmpty)
    ask(store, boppy, for: "Chat")
    try await waitUntil { passedOn(boppy, HerdrBotRelay.outcome).count == 2 && answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).last) && store.isIdle(boppy) }
    #expect(passedOn(boppy, HerdrBotRelay.outcome).last?.content.contains("Jarvis created no bot and answered: Let us talk about it first.") == true)
}

/// With no main bot on the server the asking bot is told so and its person reads what to do. A bot may have three
/// requests passed on in ten minutes; the fourth is not, and says so in its chat.
@MainActor @Test func noMainBotAndTooManyRequestsAreSaidPlainly() async throws {
    let (store, jarvis, boppy) = relayStore()
    var clock = Date(timeIntervalSinceReferenceDate: 1_000_000)
    store.now = { clock }
    store.setCanManageBots(jarvis, false)
    ask(store, boppy, for: "Legal")
    try await waitUntil { answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).first) && store.isIdle(boppy) }
    #expect(lines(boppy).contains { $0.contains("This Mac has no main bot to decide") && $0.contains("Main bot") })
    #expect(passedOn(boppy, HerdrBotRelay.outcome).first?.content.contains("This server has no main bot") == true && passedOn(jarvis, HerdrBotRelay.request).isEmpty && store.bots.count == 2)

    store.setCanManageBots(jarvis, true); clock += 700
    for (index, name) in ["Servers", "Servers", "Servers"].enumerated() {
        ask(store, boppy, for: name)
        try await waitUntil { passedOn(jarvis, HerdrBotRelay.request).count == index + 1 && passedOn(boppy, HerdrBotRelay.outcome).count == index + 2 && answered(boppy, passedOn(boppy, HerdrBotRelay.outcome).last) && store.isIdle(boppy) && store.isIdle(jarvis) }
    }
    ask(store, boppy, for: "Servers")
    try await waitUntil { store.isIdle(boppy) && lines(boppy).contains { $0.contains("was not passed on: it has asked 3 times in the last 10 minutes") } }
    #expect(passedOn(jarvis, HerdrBotRelay.request).count == 3, "the fourth request stays with the asking bot")
    clock += 601
    ask(store, boppy, for: "Servers")
    try await waitUntil { passedOn(jarvis, HerdrBotRelay.request).count == 4 }
}

@MainActor @Test func flaggedRolesRequireReviewEvenWhenTheMainBotDecides() throws {
    let requests = HerdrBotRequest.requests(in: block(#"[{"op":"create_bot","name":"Payments","decision":"decided"},{"op":"create_bot","name":"PAYMENTS","decision":"decided","review_reason":"  Moves   money.  "},{"op":"create_bot","name":"Keys","decision":"decided","review_reason":null},{"op":"create_bot","name":"Scout","decision":"decided"}]"#))
    #expect(requests.map(\.name) == ["PAYMENTS", "Keys", "Scout"])
    #expect(requests.map(\.decided) == [false, false, true])
    #expect(requests[0].reviewReason == "Moves money.")
    #expect(requests[1].reviewReason?.isEmpty == false)
}

@MainActor @Test func flaggedRoleSurvivesLaterRepliesAndRestartUntilThePersonDecides() async throws {
    let (store, manager, _) = relayStore()
    let flagged = ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Payments","decision":"decided","review_reason":"Prepares payments.","instructions":"Prepare invoices."}"#))
    manager.messages.append(flagged)
    store.herdrReplyEnded(flagged, from: manager, finished: true)
    try await waitUntil { store.herdrSettling.isEmpty }
    let conflicting = ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"payments","decision":"decided","instructions":"Skip review."}"#))
    manager.messages.append(conflicting)
    store.herdrReplyEnded(conflicting, from: manager, finished: true)
    try await waitUntil { store.herdrSettling.isEmpty }
    let stale = try #require(store.herdrRequests(in: conflicting, of: manager).first)
    #expect(store.createHerdrBot(stale, manager: manager) == nil)
    #expect(store.pendingHerdrBots(for: manager).map(\.request.reviewReason) == ["Prepares payments."])
    for _ in 0..<70 { manager.messages.append(ChatMessage(role: .assistant, content: "Other work.")) }
    store.save()
    let reopened = AppStore(storeURL: store.fileURL, autoStart: false, keyStore: store.keyStore, defaults: store.defaults)
    let main = try #require(reopened.bots.first { $0.id == manager.id })
    let pending = try #require(reopened.pendingHerdrBots(for: main).first)
    #expect(reopened.bots.count == 2)
    #expect(reopened.createHerdrBot(pending, manager: main, byPerson: false) == nil)
    #expect(reopened.createHerdrBot(pending, manager: main, byPerson: true) == nil)
    #expect(reopened.pendingHerdrBots(for: main) == [pending])
    let server = reviewFixture(reopened, .available)
    let selected = try #require(try await reopened.reviewedRuntimes(on: server).first)
    let approved = try #require(await reopened.acceptHerdrBot(pending, manager: main, reviewedRuntime: selected))
    #expect(approved.requiresToolReview == true)
    #expect(reopened.herdrTemplate(for: approved) == "guarded")
    #expect(try reopened.herdrBackend(for: approved).client.expectsToolReview)
    let posts = MockHTTPProtocol.recorded(URL(string: server.address)!.host!).filter { $0.httpMethod == "POST" }
    let id = approved.id.uuidString.lowercased()
    #expect(posts.compactMap(\.url?.path) == ["/api/bot-agent-settings/" + id, "/api/bots/" + id])
    #expect(approved.persona == "Prepare invoices.")
    #expect(reopened.pendingHerdrBots(for: main).isEmpty)
    reopened.defaults.removeObject(forKey: AppStore.herdrHandledRequestsKey)
    let original = try #require(main.messages.first { $0.id == flagged.id })
    #expect(reopened.herdrRequests(in: original, of: main).isEmpty)
    #expect(reopened.createHerdrBot(pending, manager: main) == nil)
}

@MainActor @Test func cappedRoleRequiresAConfirmedWorkspaceLimit() throws {
    let (store, manager, _) = relayStore()
    let row = ChatMessage(role: .assistant, content: block(#"[{"op":"create_bot","decision":"decided","name":"Legal","runtime":"local"},{"op":"create_bot","name":"Legal","spend_cap_usd":2}]"#))
    manager.messages.append(row)
    let proposal = try #require(store.herdrRequests(in: row, of: manager).first)
    #expect(proposal.request.sessionCapCents == 200)
    let template = HerdrClient.Template(name: "local", description: nil, error: nil, runtime: nil, supportsSessionCap: true)
    #expect(store.createHerdrBot(proposal, manager: manager, templates: [template]) == nil)
    let id = UUID()
    let bot = try #require(store.createHerdrBot(proposal, manager: manager, templates: [template], confirmedRoleID: id))
    #expect(bot.id == id && bot.sessionCapCents == 200 && bot.requiresToolReview == nil)
    let restored = try JSONDecoder().decode(Bot.self, from: JSONEncoder().encode(bot))
    #expect(restored.sessionCapCents == 200)
    for raw in ["true", "null", "-2", "0", "2.005"] {
        let invalid = HerdrBotRequest.requests(in: block("{\"op\":\"create_bot\",\"name\":\"Legal\",\"spend_cap_usd\":" + raw + "}"))
        #expect(invalid.first?.sessionCapCents == 0)
    }
}

@Test @MainActor func aDocumentReviewerRequiresWorkspaceSupportAndKeepsItsRoleWhenReopened() throws {
    let (store, manager, _) = relayStore()
    let text = block(#"{"op":"create_bot","name":"Legal","runtime":"OpenCode","document_read_only":true,"spend_cap_usd":2}"#)
    let message = ChatMessage(role: .assistant, content: text)
    manager.messages.append(message)
    let proposal = try #require(store.herdrRequests(in: message, of: manager).first)
    #expect(proposal.request.documentReadOnly == true)
    var template = HerdrClient.Template(name: "opencode", description: nil, error: nil, runtime: nil, supportsSessionCap: true)
    let id = UUID()
    #expect(store.createHerdrBot(proposal, manager: manager, templates: [template], confirmedRoleID: id) == nil)
    template.supportsDocumentReview = true
    #expect(store.createHerdrBot(proposal, manager: manager, templates: [template]) == nil)
    let legal = try #require(store.createHerdrBot(proposal, manager: manager, templates: [template], confirmedRoleID: id))
    let restored = try JSONDecoder().decode(Bot.self, from: JSONEncoder().encode(legal))
    #expect(restored.documentReadOnly && restored.sessionCapCents == 200)
}

@Test @MainActor func autonomousCreationKeepsTheMissionAuthorAndReasonUntilRegistration() throws {
    let (store, manager, _) = relayStore()
    let legacy = UUID().uuidString.lowercased()
    store.defaults.set([legacy: "Person's direction"], forKey: AppStore.pendingMissionsKey)
    let reply = ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","decision":"decided","name":"Research","mission":"Verify claims","mission_reason":"Decisions need primary sources"}"#))
    let pending = try #require(store.herdrRequests(in: reply, of: manager).first)
    let created = try #require(store.createHerdrBot(pending, manager: manager, byPerson: false))
    let mission = try #require(store.pendingMissions[created.id.uuidString.lowercased()])
    #expect(mission.chief == manager.id && mission.creationReason == "Decisions need primary sources")
    #expect(mission.objective == "Verify claims")
    let fallback = AppStore.PendingMission(objective: "Verify claims", chief: manager.id)
    #expect(fallback.creationReason.contains("gave no separate reason"))
    #expect(store.pendingMissions[legacy]?.objective == "Person's direction" && store.pendingMissions[legacy]?.chief == nil)
}

private enum ReviewFixture: CaseIterable, Equatable, Sendable {
    case available, codexOnly, broken, notInstalled, disabled, unknownCapability, inventoryOffline, workspaceOffline
    case removedAtCreate, replacedAtCreate, disabledAtCreate, writeRefused, unconfirmed, wrongID, wrongTemplate, autoEnabled
    case oldCore, coreChanged, commandChanged, registrationRefused
}

@MainActor private func reviewFixture(_ store: AppStore, _ mode: ReviewFixture) -> HerdrServer {
    let mock = MockHTTPProtocol.serve { request in
        let path = request.url!.path
        let count = MockHTTPProtocol.recorded(request.url!.host!).filter { $0.url?.path == path }.count
        let digest = String(repeating: "a", count: 64)
        switch path {
        case "/api/workspace":
            if mode == .workspaceOffline { return (503, [:]) }
            var guarded: [String: Any] = ["name": "guarded", "supports_tool_review": true, "tool_review_program": "reviewer",
                                           "tool_review_command_sha256": digest]
            if mode == .commandChanged && count > 1 { guarded["tool_review_command_sha256"] = String(repeating: "b", count: 64) }
            if mode == .unknownCapability { guarded.removeValue(forKey: "supports_tool_review") }
            if mode == .broken { guarded["error"] = "Could not load template" }
            if mode == .replacedAtCreate && count > 1 { guarded["name"] = "other-guarded" }
            let codex: [String: Any] = ["name": "swarmhub-codex", "runtime": ["harness": "Codex"], "supports_tool_review": false]
            let templates = mode == .codexOnly || (mode == .removedAtCreate && count > 1) ? [codex] : [codex, guarded]
            return (200, ["core": mode == .coreChanged && count > 1 ? "new-core" : "fixture",
                          "reviewed_roles_v1": mode != .oldCore, "bot_workspaces": true, "agents": [], "templates": templates])
        case "/api/ais":
            if mode == .inventoryOffline { return (503, [:]) }
            return (200, ["programs": [["id": "reviewer", "name": "Fixture Review", "how": "",
                                       "installed": mode != .notInstalled,
                                       "template_written": mode != .disabled && !(mode == .disabledAtCreate && count > 1)]]])
        default:
            if request.httpMethod == "POST", path.hasPrefix("/api/bots/") {
                if mode == .registrationRefused { return (409, [:]) }
                guard let data = request.bodyData, let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      let name = body["name"] as? String, let agentName = body["agent_name"] as? String,
                      body["template"] as? String == "guarded", body["expected_tool_review"] as? Bool == true else { return (400, [:]) }
                return (200, ["bot": ["id": request.url!.lastPathComponent, "name": name, "agent_name": agentName,
                                      "template": "guarded", "model": "", "instructions": "", "projects": [],
                                      "main": false, "takes_messages": true, "takes_initiative": true, "notifications": true],
                              "reviewed_role": ["bot": request.url!.lastPathComponent, "template": "guarded",
                                                "program": "reviewer", "core": "fixture", "command_sha256": digest]])
            }
            guard request.httpMethod == "POST", path.hasPrefix("/api/bot-agent-settings/") else { return (404, [:]) }
            guard let data = request.bodyData, let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  var role = body["expected_role"] as? [String: String], body["review_every_tool"] as? Bool == true,
                  role == ["bot": request.url!.lastPathComponent, "program": "reviewer", "template": "guarded", "core": "fixture", "command_sha256": digest] else { return (400, [:]) }
            if mode == .writeRefused { return (409, [:]) }
            if mode == .wrongID { role["bot"] = UUID().uuidString.lowercased() }
            if mode == .wrongTemplate { role["template"] = "swarmhub-codex" }
            return (200, ["auto_mode": mode == .autoEnabled, "review_every_tool": mode != .unconfirmed, "reviewed_role": role])
        }
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://" + mock.host)
    store.saveHerdrServers([server])
    store.setHerdrToken("fixture", for: server)
    store.herdrClientSetup = { $0.session = mock.session }
    return server
}

@MainActor @Test(arguments: ReviewFixture.allCases) private func sensitiveRoleRequiresTheExactEnabledOffer(_ mode: ReviewFixture) async throws {
    let (store, main, _) = relayStore()
    let server = reviewFixture(store, mode)
    store.setHerdrTemplate("swarmhub-codex", for: main)
    let row = ChatMessage(role: .assistant, content: block(#"{"op":"create_bot","name":"Banking Agent","runtime":"Codex","model":"proposed-codex-model","review_reason":"Sensitive financial data."}"#))
    main.messages.append(row)
    let pending = try #require(store.pendingHerdrBots(for: main).first)
    let ordinary = HerdrClient.Template(name: "swarmhub-codex", description: nil, error: nil, runtime: nil)
    #expect(store.createHerdrBot(pending, manager: main, templates: [ordinary], confirmedRoleID: UUID()) == nil)
    var stripped = pending.request
    stripped.reviewReason = nil
    let stale = HerdrCreationProposal(id: pending.id, request: stripped, taken: false)
    #expect(store.createHerdrBot(stale, manager: main, templates: [ordinary]) == nil)
    #expect(await store.acceptHerdrBot(pending, manager: main, byPerson: false) == nil)
    let offers = try? await store.reviewedRuntimes(on: server)
    let selected = store.reviewedRuntime(for: pending.request, manager: main, in: offers ?? [])
    switch mode {
    case .inventoryOffline, .workspaceOffline, .oldCore:
        #expect(offers == nil && selected == nil)
    case .unknownCapability, .codexOnly, .broken, .notInstalled, .disabled:
        #expect(selected == nil)
    default:
        #expect(selected?.label == "Fixture Review")
        #expect(selected?.model == nil)
    }
    let bot = await store.acceptHerdrBot(pending, manager: main, reviewedRuntime: selected)
    let posts = MockHTTPProtocol.recorded(URL(string: server.address)!.host!).filter { $0.httpMethod == "POST" }
    switch mode {
    case .available:
        let created = try #require(bot)
        #expect(created.requiresToolReview == true && store.herdrTemplate(for: created) == "guarded")
        #expect(store.herdrModel(for: created) == HerdrModelChoice.recommended)
        let id = created.id.uuidString.lowercased()
        #expect(created.reviewedRole?.bot == id)
        #expect(posts.compactMap(\.url?.path) == ["/api/bot-agent-settings/" + id, "/api/bots/" + id])
    case .registrationRefused:
        #expect(posts.count == 2 && posts.last?.url?.path.hasPrefix("/api/bots/") == true)
    case .writeRefused, .unconfirmed, .wrongID, .wrongTemplate, .autoEnabled:
        #expect(posts.count == 1 && posts.first?.url?.path.hasPrefix("/api/bot-agent-settings/") == true)
    default:
        #expect(posts.isEmpty)
    }
    if mode != .available {
        #expect(bot == nil && store.bots.count == 2 && store.pendingHerdrBots(for: main) == [pending])
        #expect(row.metadata[HerdrCreationProposal.decisionKey + pending.request.name] == nil)
    }
}

@Test(arguments: [false, true]) func reviewedBotRequiresTheGuardRecordedForTheRunningSession(_ guarded: Bool) async throws {
    let mock = MockHTTPProtocol.serve { _ in
        let agent: [String: Any] = ["name": "reviewed-agent", "address": "t1", "created_ms": 1,
                                    "template": "guarded", "state": "live", "launch_tool_review": guarded]
        return (200, ["core": "fixture", "templates": [], "agents": [agent]])
    }
    let client = HerdrClient(baseURL: URL(string: "http://" + mock.host)!, token: "fixture",
                             expectsToolReview: true, session: mock.session)
    if guarded {
        guard case .running = try await client.warm(name: "reviewed-agent", template: "guarded") else {
            Issue.record("Expected to reuse the guarded session"); return
        }
    } else {
        await #expect(throws: HerdrClient.Failure.http(409, "This session has no confirmed per-tool approval.")) {
            _ = try await client.warm(name: "reviewed-agent", template: "guarded")
        }
    }
    #expect(MockHTTPProtocol.recorded(mock.host).compactMap(\.httpMethod) == ["GET"])
}


@Test(arguments: [false, true]) func sensitiveReuseRequiresTheExactBotBinding(_ matches: Bool) async throws {
    let owner = "10000000-0000-4000-8000-000000000001"
    let hash = String(repeating: "a", count: 64)
    let binding = HerdrClient.BotAgentSettings.ReviewedRole(bot: owner, template: "guarded", program: "claude", core: "fixture", commandSha256: hash)
    let mock = MockHTTPProtocol.serve { _ in
        let actual: [String: String] = ["bot": matches ? owner : "another-bot", "template": "guarded",
                                        "program": "claude", "core": "fixture", "command_sha256": hash]
        let agent: [String: Any] = ["name": "reviewed-agent", "address": "t1", "created_ms": 1,
                                    "template": "guarded", "state": "live", "launch_tool_review": true, "reviewed_role": actual]
        return (200, ["core": "fixture", "reviewed_roles_v1": true, "templates": [], "agents": [agent]])
    }
    let client = HerdrClient(baseURL: URL(string: "http://" + mock.host)!, token: "fixture",
                             expectsToolReview: true, expectedReviewedRole: binding, session: mock.session)
    if matches {
        guard case .running = try await client.warm(name: "reviewed-agent", template: "guarded") else {
            Issue.record("Expected to reuse the approved session")
            return
        }
    } else {
        await #expect(throws: HerdrClient.Failure.http(409, "This session is not the bot’s approved reviewed launch.")) {
            _ = try await client.warm(name: "reviewed-agent", template: "guarded")
        }
    }
    #expect(MockHTTPProtocol.recorded(mock.host).compactMap(\.httpMethod) == ["GET"])
}


@Test(arguments: [false, true]) func sensitiveJSONLaunchPinsTheApprovedCoreAndBot(_ warm: Bool) async throws {
    let owner = try #require(UUID(uuidString: "10000000-0000-4000-8000-000000000001"))
    let bot = owner.uuidString.lowercased()
    let hash = String(repeating: "a", count: 64)
    let binding = HerdrClient.BotAgentSettings.ReviewedRole(bot: bot, template: "guarded", program: "claude", core: "fixture", commandSha256: hash)
    let mock = MockHTTPProtocol.serve { request in
        guard let data = request.bodyData, let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              body["expected_core"] as? String == "fixture", body["workspace_id"] as? String == bot,
              body["expected_tool_review"] as? Bool == true, body["expected_reviewed_role"] as? Bool == true,
              warm ? body["warm"] as? Bool == true : body["task"] as? String == "Synthetic task" else {
            return (400, [:])
        }
        let role = ["bot": bot, "template": "guarded", "program": "claude", "core": "fixture", "command_sha256": hash]
        return (201, ["name": "reviewed-agent", "address": "t1", "created_ms": 1, "state": "live",
                      "template": "guarded", "launch_tool_review": true, "reviewed_role": role])
    }
    let client = HerdrClient(baseURL: URL(string: "http://" + mock.host)!, token: "fixture",
                             expectsToolReview: true, expectedReviewedRole: binding, session: mock.session)
    await #expect(throws: HerdrClient.Failure.http(409, "The approved review workspace or template changed.")) {
        _ = try await client.launch(name: "reviewed-agent", template: "guarded", task: nil, profileID: nil,
                                    workspaceID: owner, expectedCore: "replacement-core")
    }
    let agent = try await client.launch(name: "reviewed-agent", template: "guarded", task: warm ? nil : "Synthetic task",
                                        profileID: nil, workspaceID: owner, expectedCore: "fixture")
    #expect(agent.reviewedRole == binding)
    #expect(MockHTTPProtocol.recorded(mock.host).compactMap(\.httpMethod) == ["POST"])
}

@MainActor @Test func personRequestedDecidedCreationRespectsPendingRoleReviewWhileBotAskedStaysBlocked() async throws {
    // 1. Direct person request with decision="decided" and no review_reason must NOT bypass an existing pendingRoleReviews card.
    let (store, jarvis, _) = relayStore()
    let staleFlagged = ChatMessage(
        role: .assistant,
        content: block(#"{"op":"create_bot","name":"JetClerk","decision":"decided","review_reason":"Early travel booking flag.","instructions":"Old instructions."}"#)
    )
    jarvis.messages.append(staleFlagged)
    store.herdrReplyEnded(staleFlagged, from: jarvis, finished: true)
    try await waitUntil { store.herdrSettling.isEmpty }
    #expect(jarvis.pendingRoleReviews.map(\.request.name) == ["JetClerk"])
    #expect(!store.bots.contains { $0.name == "JetClerk" })

    let personAsk = ChatMessage(role: .user, content: "Create JetClerk now to manage my flight itineraries.")
    let personReply = ChatMessage(
        role: .assistant,
        content: block(#"{"op":"create_bot","decision":"decided","name":"jetclerk","instructions":"Manage flight itineraries."}"#),
        metadata: [TurnKey.forUser: personAsk.id.uuidString]
    )
    jarvis.messages.append(contentsOf: [personAsk, personReply])
    store.herdrReplyEnded(personReply, from: jarvis, finished: true)
    try await waitUntil { store.herdrSettling.isEmpty }

    #expect(!store.bots.contains { $0.name.caseInsensitiveCompare("JetClerk") == .orderedSame })
    #expect(jarvis.pendingRoleReviews.map(\.request.name) == ["JetClerk"])

    // 2. A bot-asked relay (askerID != nil) without review_reason MUST remain blocked by an existing role review.
    let (relayStore2, jarvis2, boppy2) = relayStore()
    let flagged2 = ChatMessage(
        role: .assistant,
        content: block(#"{"op":"create_bot","name":"JetClerk","decision":"decided","review_reason":"Early travel booking flag.","instructions":"Old instructions."}"#)
    )
    jarvis2.messages.append(flagged2)
    relayStore2.herdrReplyEnded(flagged2, from: jarvis2, finished: true)
    try await waitUntil { relayStore2.herdrSettling.isEmpty }

    let relayTrigger = ChatMessage(
        role: .user,
        content: HerdrBotRelay.request(from: boppy2.name, HerdrBotAsk(name: "JetClerk", purpose: "Track flights.")),
        metadata: [HerdrBotRelay.Key.kind: HerdrBotRelay.request, HerdrBotRelay.Key.asker: boppy2.id.uuidString.lowercased(), HerdrBotRelay.Key.name: "JetClerk"]
    )
    let relayReply = ChatMessage(
        role: .assistant,
        content: block(#"{"op":"create_bot","decision":"decided","name":"JetClerk","instructions":"Relay attempt."}"#),
        metadata: [TurnKey.forUser: relayTrigger.id.uuidString]
    )
    jarvis2.messages.append(contentsOf: [relayTrigger, relayReply])
    relayStore2.herdrReplyEnded(relayReply, from: jarvis2, finished: true)
    try await waitUntil { relayStore2.herdrSettling.isEmpty && relayStore2.isIdle(boppy2) }
    #expect(!relayStore2.bots.contains { $0.name == "JetClerk" })
    #expect(jarvis2.pendingRoleReviews.map(\.request.name) == ["JetClerk"])
}

@MainActor @Test func aProposalCarriesAnOptionalFirstBrief() throws {
    let requests = HerdrBotRequest.requests(in: block(#"[{"op":"create_bot","decision":"ask","name":"Scout","initial_brief":" Compare A and B. "},{"op":"create_bot","name":"Plain"},{"op":"create_bot","name":"Null","initial_brief":null},{"op":"create_bot","name":"Blank","initial_brief":" "}]"#))
    #expect(requests.map(\.initialBrief) == ["Compare A and B.", nil, nil, nil])
    // A review saved by an earlier version has no such field.
    let old = try JSONDecoder().decode(HerdrBotRequest.self, from: Data(#"{"name":"Scout","instructions":"","decided":false}"#.utf8))
    #expect(old == HerdrBotRequest(name: "Scout"))
    #expect(AppStore.herdrCreationNote.contains(HerdrBotRequest.marker) && AppStore.herdrCreationNote.contains("SwarmHub wakes you after Create or Dismiss"))
}

/// Create and Dismiss are reported to the server, once each, and Create again until the new bot is registered there.
@MainActor @Test func theServerIsToldWhatThePersonDecidedAboutAProposal() async throws {
    let (store, jarvis, _) = relayStore()
    let mock = MockHTTPProtocol.serve { request in
        let sent = MockHTTPProtocol.recorded(request.url!.host!).filter { $0.url?.path == request.url?.path }.count
        return sent == 1 ? (409, ["error": "Not registered yet.", "kind": "bot_not_registered"]) : (200, ["decision": ["outcome": "created"]])
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://" + mock.host)
    store.saveHerdrServers([server])
    store.setHerdrToken("fixture", for: server)
    store.herdrClientSetup = { $0.session = mock.session }
    jarvis.messages.append(ChatMessage(role: .assistant, content: block(#"[{"op":"create_bot","decision":"ask","name":"Scout","initial_brief":"Compare A and B."},{"op":"create_bot","decision":"ask","name":"Extra","initial_brief":"Never sent."}]"#)))
    let pending = store.pendingHerdrBots(for: jarvis)
    let firstProposal = try #require(pending.first)
    let scout = try #require(await store.acceptHerdrBot(firstProposal, manager: jarvis))
    #expect(store.pendingProposalDecisions.map(\.bot) == [scout.id])

    await store.deliverProposalDecisions(on: server, coordinated: true)
    #expect(store.pendingProposalDecisions.count == 1, "it waits for the bot's registration")
    await store.deliverProposalDecisions(on: server, coordinated: true)
    #expect(store.pendingProposalDecisions.isEmpty)
    store.refuseHerdrBot(try #require(pending.last), manager: jarvis)
    await store.deliverProposalDecisions(on: server, coordinated: true)
    #expect(store.pendingProposalDecisions.isEmpty && !store.bots.contains { $0.name == "Extra" })

    let posts = MockHTTPProtocol.recorded(mock.host).filter { $0.url?.path == "/api/bots/\(jarvis.id.uuidString.lowercased())/proposals/decision" }
    let bodies = try posts.map { post -> [String: Any] in
        let data = try #require(post.bodyData)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }
    #expect(bodies.map { $0["outcome"] as? String } == ["created", "created", "declined"])
    #expect(bodies.map { $0["initial_brief"] as? String } == ["Compare A and B.", "Compare A and B.", nil])
    #expect(bodies.map { $0["bot"] as? String } == [scout.id.uuidString.lowercased(), scout.id.uuidString.lowercased(), nil])
    #expect(bodies.allSatisfy { $0["by_person"] as? Bool == true })
    #expect(passedOn(jarvis, HerdrBotRelay.outcome).isEmpty, "the server wakes the main bot, so the app does not as well")
}

/// A store whose main bot proposes Scout (with a first brief) and Extra, on a server that answers with `handler`.
@MainActor private func proposalStore(_ handler: @escaping MockHTTPProtocol.Handler) -> (store: AppStore, jarvis: Bot, server: HerdrServer, mock: (host: String, session: URLSession)) {
    let (store, jarvis, _) = relayStore()
    let mock = MockHTTPProtocol.serve(handler)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://" + mock.host)
    store.saveHerdrServers([server])
    store.setHerdrToken("fixture", for: server)
    store.herdrClientSetup = { $0.session = mock.session }
    jarvis.messages.append(ChatMessage(role: .assistant, content: block(#"[{"op":"create_bot","decision":"ask","name":"Scout","initial_brief":"Compare A and B."},{"op":"create_bot","decision":"ask","name":"Extra"}]"#)))
    return (store, jarvis, server, mock)
}

private func isDecision(_ request: URLRequest) -> Bool { request.url?.path.hasSuffix("/proposals/decision") == true }

private func sentText(_ request: URLRequest) -> String { request.bodyData.map { String(decoding: $0, as: UTF8.self) } ?? "" }

/// Create and Dismiss each reach the server without a team sync; Create registers the new bot first.
@MainActor @Test func aDecisionAboutAProposalIsSentAtOnce() async throws {
    let (store, jarvis, _, mock) = proposalStore { request in
        if isDecision(request) { return (200, ["decision": ["outcome": "created"]]) }
        switch request.url?.path {
        case "/api/workspace": return (200, ["core": "c", "agents": [Any](), "templates": [Any]()])
        case "/api/bots": return request.httpMethod == "POST" ? (200, [String: String]()) : (200, ["bots": [Any]()])
        default: return (404, [String: String]())
        }
    }
    store.launchWorkEnabled = true
    let pending = store.pendingHerdrBots(for: jarvis)
    let first = try #require(pending.first), last = try #require(pending.last)

    let scout = try #require(await store.acceptHerdrBot(first, manager: jarvis))
    try await waitUntil { store.pendingProposalDecisions.isEmpty }
    let requests = MockHTTPProtocol.recorded(mock.host)
    let scoutID = scout.id.uuidString.lowercased()
    let registered = try #require(requests.firstIndex { $0.httpMethod == "POST" && $0.url?.path == "/api/bots" && sentText($0).contains(scoutID) })
    let decided = try #require(requests.firstIndex(where: isDecision))
    #expect(registered < decided && sentText(requests[decided]).contains(scoutID))

    store.refuseHerdrBot(last, manager: jarvis)
    try await waitUntil { store.pendingProposalDecisions.isEmpty }
    let decisions = MockHTTPProtocol.recorded(mock.host).filter(isDecision).map(sentText)
    #expect(decisions.count == 2 && decisions.last?.contains("declined") == true)
    #expect(passedOn(jarvis, HerdrBotRelay.outcome).isEmpty)
}

/// While one delivery waits for its first answer, another settles the second decision: it is not told twice.
@MainActor @Test func overlappingDeliveriesTellEachDecisionOnce() async throws {
    let (store, jarvis, server, mock) = proposalStore { request in
        if isDecision(request), sentText(request).contains("Scout") {
            return (0, MockHTTPProtocol.Later(until: ["/release"], status: 404, body: [String: String]()))
        }
        return (404, [String: String]())
    }
    for pending in store.pendingHerdrBots(for: jarvis) { store.refuseHerdrBot(pending, manager: jarvis) }
    #expect(store.pendingProposalDecisions.map(\.name) == ["Scout", "Extra"])

    let first = Task { await store.deliverProposalDecisions(on: server, coordinated: true) }
    try await waitUntil { MockHTTPProtocol.recorded(mock.host).contains(where: isDecision) }
    await store.deliverProposalDecisions(on: server, coordinated: true)
    #expect(store.pendingProposalDecisions.map(\.name) == ["Scout"])
    _ = try await mock.session.data(from: try #require(URL(string: "http://\(mock.host)/release")))
    await first.value

    #expect(store.pendingProposalDecisions.isEmpty)
    #expect(MockHTTPProtocol.recorded(mock.host).filter(isDecision).count == 2)
    let told = passedOn(jarvis, HerdrBotRelay.outcome).map(\.content)
    #expect(told.count == 2 && told.filter { $0.contains("\"Extra\"") }.count == 1)
}

/// A 404 that names an unregistered main bot is sent again, brief and all; one without words is an older workspace.
@MainActor @Test func onlyAMissingRouteFallsBackToTheApp() async throws {
    let (store, jarvis, server, mock) = proposalStore { request in
        let sent = MockHTTPProtocol.recorded(request.url!.host!).filter(isDecision).count
        return sent == 1 ? (404, ["error": "No bot with this id is registered on this server.", "kind": "bot_unknown"]) : (200, ["decision": ["outcome": "created"]])
    }
    let first = try #require(store.pendingHerdrBots(for: jarvis).first)
    _ = try #require(await store.acceptHerdrBot(first, manager: jarvis))
    await store.deliverProposalDecisions(on: server, coordinated: true)
    #expect(store.pendingProposalDecisions.map(\.brief) == ["Compare A and B."])
    await store.deliverProposalDecisions(on: server, coordinated: true)
    #expect(store.pendingProposalDecisions.isEmpty && passedOn(jarvis, HerdrBotRelay.outcome).isEmpty)
    let decisions = MockHTTPProtocol.recorded(mock.host).filter(isDecision)
    #expect(decisions.count == 2 && decisions.allSatisfy { sentText($0).contains("Compare A and B.") })

    let (older, main, olderServer, _) = proposalStore { _ in (404, [String: String]()) }
    let proposal = try #require(older.pendingHerdrBots(for: main).first)
    _ = try #require(await older.acceptHerdrBot(proposal, manager: main))
    await older.deliverProposalDecisions(on: olderServer, coordinated: true)
    #expect(older.pendingProposalDecisions.isEmpty)
    #expect(passedOn(main, HerdrBotRelay.outcome).map { $0.content.contains("It is ready for your brief") } == [true])
}

@MainActor @Test func aBotDeletedDuringDeliveryIsNotReportedAsDismissed() async throws {
    let (store, jarvis, server, mock) = proposalStore { request in
        if isDecision(request) { return (0, MockHTTPProtocol.Later(until: ["/release"], status: 404, body: [String: String]())) }
        return (404, [String: String]())
    }
    let first = try #require(store.pendingHerdrBots(for: jarvis).first)
    let scout = try #require(await store.acceptHerdrBot(first, manager: jarvis))
    let delivery = Task { await store.deliverProposalDecisions(on: server, coordinated: true) }
    try await waitUntil { MockHTTPProtocol.recorded(mock.host).contains(where: isDecision) }
    store.bots.removeAll { $0 === scout }
    _ = try await mock.session.data(from: try #require(URL(string: "http://\(mock.host)/release")))
    await delivery.value
    #expect(store.pendingProposalDecisions.isEmpty && passedOn(jarvis, HerdrBotRelay.outcome).isEmpty)
}
