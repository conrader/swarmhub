import AppKit
import SwiftUI
import Foundation
import Testing
@testable import AgentApp

// The setup wizard: where bots run, Connect, the server's AIs, the main bot and the optional bots, its one write, and where it opens.

private let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()

@MainActor private func wizardStore(_ defaults: UserDefaults = isolatedDefaults(), keys: InMemoryKeyStore = InMemoryKeyStore()) -> AppStore {
    AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: defaults)
}

private let boxServer = HerdrServer(id: "box1", name: "Box", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "box.example.com", sshUser: "deploy")
private func model(_ id: String, _ label: String? = nil) -> HerdrClient.Template.Model { .init(id: id, label: label) }
/// Two agent programs by the server's own names; the first lists three models, the second none it can name.
private let programOne = HerdrProgram(template: "one", name: "Program One", takesModel: true, models: [model("first-model", "First"), model("second-model", "Second")])
private let programTwo = HerdrProgram(template: "two", name: "Program Two", takesModel: true, models: [model("other-model")])
private let serverOffer = HerdrOffer(programs: [programOne, programTwo], running: ["someone-abc123"])

private let readyWizardAIs = serverOffer.programs.map {
    HerdrAIRow(id: $0.template, name: $0.name, template: $0.template, state: .signedIn)
}

/// Continue on Connect, then on "Your AIs" with every program the server offers signed in.
private func throughAIs(_ flow: inout SetupFlow) {
    flow.apply(.advance)
    flow.apply(.aiRows(flow.herdrOffer?.programs.map { HerdrAIRow(id: $0.template, name: $0.name, template: $0.template, state: .signedIn) } ?? []))
    flow.apply(.advance)
}

@Test func thisMacWithNothingRunningStaysOnConnectAndAServerWithNoProgramGetsOneOnYourAIs() {
    var flow = SetupFlow(); flow.apply(.pickHerdr(.local)); flow.apply(.herdrTest(.nothingHere(port: 8787)))
    #expect(flow.step == .herdr && flow.herdrNothingHere == 8787 && !flow.herdrReady, "a Mac with no Herdr running stays on the screen that says how to start one")
    flow.apply(.advance); #expect(flow.step == .herdr)
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: HerdrOffer())))
    #expect(flow.herdrNoPrograms && flow.herdrReady, "a server with no AI yet goes on to the step that installs one")
    flow.apply(.advance); #expect(flow.step == .ais && flow.aiRows == nil && !flow.aisReady)
    flow.apply(.aiRows([])); flow.apply(.advance); #expect(flow.step == .ais, "no AI, no main bot")
}

@Test func aServerWithOneProgramEndsOnTheMainBot() {
    var flow = SetupFlow(); flow.apply(.pickHerdr(.ssh)); flow.herdr.sshDestination = "box.example.com"
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: HerdrOffer(programs: [programTwo])))); throughAIs(&flow)
    #expect(flow.step == .mainBot && flow.moreChoices.isEmpty && flow.isLastWizardStep && flow.mainBot.template == "two")
    flow.apply(.advance); #expect(flow.step == .mainBot, "there is no step after it")
}

@Test func aSavedServerStartsOnTheMainBotAndOffersToKeepItsMainBot() {
    var flow = SetupFlow(saved: boxServer)
    #expect(flow.step == .mainBot && flow.readsSavedServer && flow.canGoBack && !flow.mainBotReady && flow.herdr == HerdrServerDraft(server: boxServer))
    let jarvis = HerdrSetupBot(id: UUID(), name: "Jarvis", isMain: true, template: "one"), research = HerdrSetupBot(id: UUID(), name: "Research", isMain: false)
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer), bots: [jarvis, research]))
    #expect(!flow.mainBotReady)
    flow.apply(.aiRows(serverOffer.programs.map { HerdrAIRow(id: $0.template, name: $0.name, template: $0.template, state: .signedIn) }))
    #expect(flow.step == .mainBot && !flow.readsSavedServer && flow.keptMainBot == jarvis && flow.mainBotName == "Jarvis" && flow.mainBotReady, "its main bot stays unless the person says otherwise")
    #expect(flow.moreChoices == [programTwo], "the kept bot's program needs no second bot")
    flow.mainBot.keep = research.id; #expect(flow.keptMainBot == research && flow.moreChoices == [programTwo], "a bot with no program of its own starts from the server's first")
    flow.mainBot.keep = nil; flow.mainBot.name = "research"
    #expect(flow.mainBotProblem == WizardCopy.nameTaken("research") && !flow.mainBotReady, "a name already on the server is refused")
    flow.mainBot.name = "Ada"; #expect(flow.mainBotReady)
    flow.apply(.back); #expect(flow.step == .welcome && flow.herdrOffer == nil)
    // A saved server that cannot be read shows its own Connect screen, with the reason, and Back still leads to Welcome.
    var broken = SetupFlow(saved: boxServer); broken.apply(.herdrTest(.failed("down")))
    #expect(broken.step == .herdr && broken.herdrFailure == "down" && broken.herdr.sshDestination == "deploy@box.example.com")
    broken.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer))); throughAIs(&broken)
    #expect(broken.step == .mainBot); broken.apply(.back); #expect(broken.step == .ais); broken.apply(.back); broken.apply(.back); #expect(broken.step == .welcome)
}

@Test func theMainBotDraftFollowsWhatTheServerOffers() {
    var draft = HerdrMainBotDraft(); draft.template = "gone"; draft.model = "second-model"
    draft.begin(offer: serverOffer, bots: [])
    #expect(draft.template == "one" && draft.model.isEmpty && draft.avatar != .unpicked, "a program the server does not have falls back to its first")
    draft.model = "second-model"; draft.begin(offer: serverOffer, bots: []); #expect(draft.model == "second-model", "a model the server still offers stays")
    draft.model = "gone"; draft.begin(offer: serverOffer, bots: []); #expect(draft.model.isEmpty)
    let look = draft.avatar; draft.avatar = .mark(shape: "star", colour: "blue"); draft.begin(offer: serverOffer, bots: [])
    #expect(look != .unpicked && draft.avatar == .mark(shape: "star", colour: "blue"), "a chosen avatar stays")
}

@MainActor @Test func theWizardsLastButtonCreatesTheMainBotAndTheTickedBots() throws {
    let keys = InMemoryKeyStore(), store = wizardStore(keys: keys)
    store.bots = [Bot(name: "Sample", isDemo: true)]
    var draft = HerdrServerDraft(kind: .ssh); draft.sshDestination = "box.example.com"
    #expect(store.setupHerdrID(for: draft) == "default", "the first server takes the stand-in's place")
    let server = try #require(draft.server(id: store.setupHerdrID(for: draft)))
    var main = HerdrMainBotDraft(); main.begin(offer: serverOffer, bots: [])
    main.name = " Ada "; main.instructions = "You run my projects."; main.avatar = .mark(shape: "star", colour: "blue"); main.model = "second-model"
    #expect(throws: AppStore.SetupCommitError.notTested) { try store.commitSetupWizard(server: nil, key: nil, main: main, more: [], offer: serverOffer, aiRows: readyWizardAIs) }
    var unnamed = main; unnamed.name = " "
    #expect(throws: AppStore.SetupCommitError.nothingChosen) { try store.commitSetupWizard(server: server, key: nil, main: unnamed, more: [], offer: serverOffer, aiRows: readyWizardAIs) }
    #expect(store.bots.count == 1 && store.defaults.string(forKey: HerdrServer.listKey) == nil, "a refused commit leaves nothing behind")

    let ada = try store.commitSetupWizard(server: server, key: "read-from-server", main: main, more: [programTwo], offer: serverOffer, aiRows: readyWizardAIs)
    #expect(ada.name == "Ada" && ada.persona == "You run my projects." && ada.backend == .herdr && ada.avatarMark == AvatarMark(shape: "star", colour: "blue"))
    #expect(store.createsHerdrBots(ada) && store.herdrMainBot(on: server) === ada && store.herdrSteers(ada), "it is the server's main bot, and steers like every Herdr bot")
    #expect(store.herdrTemplate(for: ada) == "one" && store.herdrModel(for: ada) == "second-model")
    #expect(store.bots.map(\.name) == ["Ada", "Program Two"] && store.selectedBot === ada && !store.bots.contains(where: \.isDemo))
    let two = store.bots[1]
    #expect(two.backend == .herdr && !two.canManageBots && store.herdrTemplate(for: two) == "two" && store.herdrModel(for: two) == HerdrModelChoice.recommended, "an explicitly added bot uses its agent’s recommendation")
    #expect(store.herdrServers == [server] && keys.key(for: "herdr") == "read-from-server" && FirstRun.state(store.defaults) == .done)
    #expect(store.herdrLanding?.bot == ada.id && store.herdrFirstReplyHint(for: ada) == WizardCopy.firstReply("Ada"), "no agent runs for it yet, so the first reply takes longer")
    #expect(!FirstRun.needsWizard(defaults: store.defaults, bots: store.bots) && store.wizardStart().step == .mainBot && !store.setupAddsServer, "set up: one server, so the wizard opens on it and never adds another")
    #expect(throws: AppStore.SetupCommitError.nothingChosen) { try store.commitSetupWizard(server: server, key: nil, main: main, more: [], offer: serverOffer, aiRows: readyWizardAIs) }
    #expect(store.bots.count == 2, "the same button twice makes no second main bot")
    ada.messages.append(ChatMessage(role: .user, content: "hi")); #expect(store.herdrFirstReplyHint(for: ada) == nil, "the line is gone with the first message")
    #expect(store.setupHerdrID(for: draft) == "default", "the same place again updates its server")

    // Again on the same server: the main bot is offered to stay, and keeping it adds nothing.
    let bots = store.setupHerdrBots(on: server)
    #expect(bots.map(\.name) == ["Ada", "Program Two"] && bots.map(\.isMain) == [true, false] && bots.map(\.template) == ["one", "two"])
    var again = HerdrMainBotDraft(); again.begin(offer: serverOffer, bots: bots)
    #expect(again.keep == ada.id)
    #expect(try store.commitSetupWizard(server: server, key: nil, main: again, more: [], offer: serverOffer, aiRows: readyWizardAIs) === ada && store.bots.count == 2 && store.createsHerdrBots(ada))
    // Another bot of the server takes the role; the main bot before it loses it, so there is one per server.
    again.keep = two.id
    let running = HerdrOffer(programs: serverOffer.programs, running: [HerdrBackend.agentName(botName: two.name, botID: two.id)])
    #expect(try store.commitSetupWizard(server: server, key: nil, main: again, more: [], offer: running, aiRows: readyWizardAIs) === two && store.createsHerdrBots(two) && !store.createsHerdrBots(ada))
    #expect(store.herdrLanding == nil, "its agent already runs, so the chat is not marked for the line about a slower first reply")
    // A new main bot beside them.
    var third = HerdrMainBotDraft(); third.begin(offer: serverOffer, bots: store.setupHerdrBots(on: server)); third.keep = nil; third.name = "Grace"
    let grace = try store.commitSetupWizard(server: server, key: nil, main: third, more: [], offer: serverOffer, aiRows: readyWizardAIs)
    #expect(store.bots.first === grace && store.herdrMainBot(on: server) === grace && !store.createsHerdrBots(two) && grace.persona == Bot.defaultPersona && store.herdrModel(for: grace) == HerdrModelChoice.recommended)
}

@MainActor @Test func theWizardOpensOnTheMainBotOfTheServer() {
    let store = wizardStore()
    #expect(store.wizardStart().step == .herdr && store.wizardStart().place == .local && !store.setupAddsServer, "nothing set up: This Mac")
    store.saveHerdrServer(boxServer, token: "t")
    let first = store.wizardStart()
    #expect(first.step == .mainBot && first.readsSavedServer && first.herdr.sshDestination == "deploy@box.example.com" && !store.setupAddsServer, "a server that is set up skips Connect")
    let other = Bot(name: "Other", backend: .herdr); store.bots = [other]; other.canManageBots = true
    #expect(store.wizardStart().step == .mainBot && !store.setupAddsServer, "THE server has its main bot: still no second server")
    #expect(store.setupHerdrBots(on: boxServer) == [HerdrSetupBot(id: other.id, name: "Other", isMain: true, template: nil, look: other.avatarLook)])
    // The stand-in for a list that was never saved is found by its place, so "This Mac" keeps the id the launch token belongs to.
    let fresh = wizardStore()
    #expect(fresh.setupHerdrID(for: HerdrServerDraft(kind: .local)) == HerdrServer.defaultID)
    var elsewhere = HerdrServerDraft(kind: .local); elsewhere.port = "9001"
    #expect(fresh.setupHerdrID(for: elsewhere) == HerdrServer.defaultID, "nothing is set up yet, so the first server takes the stand-in's place")
}

/// A setup window the system brings back at launch closes itself; one that was asked for, and a render, stay.
@MainActor @Test func aSetupWindowNobodyAskedForDoesNotStay() {
    #expect(SetupView.cameBackUnasked(preset: nil, generation: 0), "shown before anything in this run asked for it")
    #expect(!SetupView.cameBackUnasked(preset: nil, generation: 1) && !SetupView.cameBackUnasked(preset: SetupFlow(), generation: 0))
    let store = wizardStore()
    #expect(store.setupGeneration == 0, "a launch has asked for nothing yet")
}

/// Every failure of Connect is told apart, in the setup window's words.
@Test func connectSaysWhatIsWrong() {
    let typed = HerdrServer(id: "t", name: "127.0.0.1", kind: .address, address: "http://127.0.0.1:8787")
    func line(_ error: Error, _ server: HerdrServer = typed, readingKey: Bool = false) -> String { HerdrSetupProblem.of(error, readingKey: readingKey).line(for: server) }
    #expect(HerdrSetupProblem.of(HerdrClient.Failure.unauthorized) == .wrongKey && line(HerdrClient.Failure.unauthorized).contains("did not accept the access key"))
    #expect(HerdrSetupProblem.of(URLError(.cannotConnectToHost)) == .unreachable && line(URLError(.timedOut)).contains("not reachable"))
    #expect(HerdrSetupProblem.of(HerdrClient.Failure.http(503, "Cannot reach Herdr Core.")) == .noCore && line(HerdrSetupProblem.noCore).contains("Herdr Core is not running"))
    #expect(line(HerdrSetupProblem.noPrograms).contains("no AI is set up"))
    #expect(HerdrSetupProblem.of(HerdrClient.Failure.http(500, "boom")) == .other("boom") && line(HerdrClient.Failure.refusedHost) == HerdrClient.Failure.refusedHost.localizedDescription)
    #expect(HerdrSetupProblem.of(BackendError.unavailable(HerdrBackend.missingToken)) == .noKey && line(BackendError.unavailable("else")) == "else")
    #expect(line(HerdrTunnel.Failure.ended("deploy@box: Permission denied (publickey)."), boxServer).hasPrefix("box.example.com refused the login"))
    #expect(line(HerdrTunnel.Failure.ended("ssh: Could not resolve hostname box.example.com: nodename nor servname provided"), boxServer) == "No server named box.example.com was found. Check the name.")
    #expect(line(HerdrTunnel.Failure.ended("ssh: connect to host box.example.com port 22: Operation timed out"), boxServer).contains("not reachable over SSH"))
    #expect(HerdrSetupProblem.of(HerdrTunnel.Failure.ended("cat: /home/deploy/.config/swarmhub-herdr/token: No such file or directory"), readingKey: true) == .sshNoService)
    #expect(HerdrSetupProblem.of(HerdrTunnel.Failure.ended("cat: x: No such file or directory")) == .sshFailed("cat: x: No such file or directory"), "only while the key file was being read")
    #expect(HerdrSetupProblem.of(HerdrTunnel.Failure.timedOut) == .sshNoAnswer && line(HerdrTunnel.Failure.timedOut, boxServer).contains("nothing answers on its port 8787"))
    let all: [HerdrSetupProblem] = [.unreachable, .sshFailed("x"), .sshNoService, .sshNoAnswer, .noKey, .wrongKey, .noCore, .noPrograms]
    let lines = all.flatMap { problem in [typed, boxServer, HerdrServerList.servers(json: nil, legacyAddress: nil)[0]].map { problem.line(for: $0) } }
    #expect(Set(all.map { $0.line(for: typed) }).count == all.count && !lines.contains { $0.localizedCaseInsensitiveContains("token") }, "each has its own line, and the wizard says access key")
}

@Test func theOfferNamesProgramsAndModelsAsTheServerDoes() {
    let again = HerdrProgram(template: "two-next", name: "Program Two", takesModel: true, models: [])
    let offer = HerdrOffer(programs: [programOne, programTwo, again], running: ["jarvis-abc123"])
    #expect(programOne.defaultModel == model("first-model", "First") && HerdrProgram.modelName(model("other-model")) == "other-model" && again.defaultModel == nil)
    #expect(offer.label(programOne) == "Program One" && offer.label(again) == "Program Two · two-next" && offer.names == "Program One and Program Two")
    #expect(!offer.startsAgent(named: "renamed-abc123") && offer.startsAgent(named: "jarvis-ffffff"))
    #expect(offer.others(than: "one", taken: [], names: []).map(\.template) == ["two"] && offer.others(than: "two-next", taken: [], names: []).map(\.template) == ["one"])
    #expect(offer.others(than: "one", taken: ["two-next"], names: []).isEmpty && offer.others(than: "one", taken: [], names: ["program two"]).isEmpty)
}

/// The wizard's words name no older software, no agent program and no model, and say "access key".
@Test func theWizardsWordsArePlain() throws {
    let lower = WizardCopy.all.map { $0.lowercased() }
    for word in ["token", "mock", "keychain", "template"] { #expect(!lower.contains { $0.contains(word) }, "the wizard says \(word)") }
    #expect(WizardCopy.steps.count == SetupFlow.Step.coreSteps.count && WizardCopy.stepLabel(1) == "Step 2 of 2: Your AI" && !WizardCopy.all.contains(""))
    for word in ["terminal", "shell", "command line"] { #expect(!lower.contains { $0.contains(word) }, "the wizard sends nobody to a \(word)") }
    #expect(WizardCopy.addBots(1) == "Add 1 bot" && WizardCopy.createBots(3) == "Create 3 bots" && WizardCopy.canRun("One", count: 1) == "Your bots can run on One.")
    // The wizard's views take their words from the copy enums, like the rest of the setup window.
    let literal = try NSRegularExpression(pattern: #"(\b(Text|Button|Label|TextField|SecureField|Toggle|Picker|Section|DisclosureGroup|LabeledContent)|\.help)\(\s*""#)
    for file in ["SetupHerdrSteps.swift", "SetupAIsStep.swift"] {
        let text = try String(contentsOf: repoRoot.appending(path: "Sources/AgentApp/Setup/" + file), encoding: .utf8)
        #expect(literal.numberOfMatches(in: text, range: NSRange(text.startIndex..., in: text)) == 0, "\(file) passes a string literal to a control")
    }
}

@Test func remoteSetupIsOfferedOnlyForTheTestedDestination() throws {
    var flow = SetupFlow()
    flow.apply(.pickHerdr(.ssh))
    flow.herdr.sshDestination = "qa@box.example.com"
    let server = try #require(flow.herdr.server(id: "qa-server"))
    flow.apply(.herdrTest(.sshSetupAvailable(server, .sshNoService)))
    #expect(flow.sshSetupTarget == server)
    flow.herdr.sshDestination = "qa@another.example.com"
    #expect(flow.sshSetupTarget == nil)
    flow.herdr.sshDestination = "qa@box.example.com"
    flow.apply(.herdrTest(.failed(HerdrSetupProblem.wrongKey.line(for: server))))
    #expect(flow.sshSetupTarget == nil)
    flow.apply(.herdrTest(.sshLoginRequired(server)))
    #expect(flow.sshSetupTarget == nil)
}

@Test func theWizardGoesFromWhereToConnectToTheMainBotToMoreBots() {
    var flow = SetupFlow()
    #expect(flow.step == .herdr && flow.place == .local && !flow.canGoBack, "the window opens on This Mac")
    flow.apply(.pickHerdr(.ssh))
    #expect(flow.step == .herdr && flow.herdr.kind == .ssh && flow.canGoBack && !flow.herdrReady)
    flow.herdr.sshDestination = "box.example.com"
    flow.apply(.herdrTest(.failed("no"))); #expect(flow.step == .herdr && flow.herdrFailure == "no" && !flow.herdrReady)
    flow.apply(.advance); #expect(flow.step == .herdr, "Continue does nothing until Test has passed")
    flow.apply(.herdrTest(.connected(server: boxServer, key: "k", offer: serverOffer)))
    #expect(flow.step == .herdr && flow.herdrReady && flow.herdrServer == boxServer && flow.herdrKey == "k", "a passed Test stays on Connect and shows its result")
    flow.herdr.sshDestination = "other@box.example.com"; #expect(!flow.herdrReady, "a result only counts for the fields it was tested with")
    flow.herdr.sshDestination = "box.example.com"; throughAIs(&flow)
    #expect(flow.step == .mainBot && flow.mainBot.keep == nil && flow.mainBot.name == WizardCopy.suggestedName)
    #expect(flow.mainBot.template == "one" && flow.mainBot.model == HerdrModelChoice.recommended && flow.mainBotReady, "the first program uses its recommendation")
    #expect(flow.moreChoices.map(\.template) == ["two"] && !flow.isLastWizardStep)
    flow.mainBot.name = "  "; #expect(flow.mainBotProblem == WizardCopy.nameMissing && !flow.mainBotReady)
    flow.apply(.advance); #expect(flow.step == .mainBot, "a main bot without a name does not go on")
    flow.mainBot.name = "Ada"; flow.apply(.advance)
    #expect(flow.step == .moreBots && flow.moreBots.isEmpty && flow.moreChosen.isEmpty && flow.isLastWizardStep, "nothing is ticked, so nothing is added unasked")
    flow.moreBots = ["two"]; #expect(flow.moreChosen == [programTwo])
    flow.apply(.back); #expect(flow.step == .mainBot); flow.apply(.back); #expect(flow.step == .ais && flow.aisReady)
    flow.apply(.back); #expect(flow.step == .herdr && flow.herdrReady, "back on Connect the result still stands")
    flow.apply(.back); #expect(flow.step == .herdr && flow.place == .local && flow.herdr.kind == .local && flow.herdrServer == nil && !flow.canGoBack, "back from a server is This Mac again")
    // Between the two ways to a server there is no further step: Back leads to This Mac from either.
    flow.apply(.pickHerdr(.ssh)); flow.apply(.pickHerdr(.address)); #expect(flow.herdr.kind == .address)
    flow.apply(.back); #expect(flow.place == .local && !flow.canGoBack)
}

/// Default suite: the wizard's screens render through the renderer's own environment, each differently.
@MainActor @Test func theWizardsStepsRender() async throws {
    let store = SetupPreview.makeStore(); store.isSetupPreview = false
    let updater = AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"])
    let flows = HeadlessHerdrShots.wizardFlows(server: boxServer, thisMac: store.herdrServers[0])
    #expect(flows.count == HeadlessHerdrShots.wizard.count - 1, "every shot but the chat is a state of the window")
    #expect(flows.map(\.step) == [.welcome, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .herdr, .ais, .mainBot, .mainBot, .mainBot, .mainBot, .mainBot, .moreBots, .moreBots])
    var sizes: [Int] = []
    for index in [0, 4, 13, 14, 19] {
        let data = try #require(await HeadlessSetup.png(SetupView(preset: flows[index]), store: store, updater: updater, size: HeadlessSetup.size))
        let image = try #require(NSBitmapImageRep(data: data))
        #expect(image.pixelsWide > 0 && data.count > 4_000, "\(HeadlessHerdrShots.wizard[index]) looks blank"); sizes.append(data.count)
    }
    #expect(Set(sizes).count == sizes.count)
    #expect(store.bots.isEmpty && store.defaults.string(forKey: HerdrServer.listKey) == nil, "showing the wizard writes nothing")
}

@Test func bothProgramsStartWithOneBotAndAnEditableRecommendation() {
    let codex = HerdrProgram(template: "cx", name: "Codex", takesModel: true, models: [model("other"), model("gpt-sol")])
    let claude = HerdrProgram(template: "cc", name: "Claude", takesModel: true, models: [model("opus"), model("sonnet")])
    let offer = HerdrOffer(programs: [claude, codex])
    var flow = SetupFlow()
    flow.apply(.pickHerdr(.local))
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: offer)))
    #expect(flow.herdrReady && flow.moreChosen.isEmpty)
    #expect(flow.mainBot.template == "cc" && flow.mainBot.model == HerdrModelChoice.recommended)
    throughAIs(&flow)
    flow.selectMainProgram(codex)
    #expect(flow.mainBot.template == "cx" && flow.moreChosen.isEmpty)
    flow.selectMainProgram(claude)
    #expect(HerdrModelChoice.suggested(program: "Claude Code", offered: claude.models)?.id == "sonnet")
    #expect(HerdrModelChoice.suggested(program: "Codex", offered: codex.models)?.id == "gpt-sol")
    #expect(HerdrModelChoice.suggested(program: "OpenCode", offered: [model("openrouter/qwen/example")]) == nil)
    flow.mainBot.model = "opus"
    flow.apply(.back)
    flow.apply(.advance)
    #expect(flow.step == .mainBot && flow.mainBot.model == "opus", "a signed-in AI the person chose keeps its model")
}


@Test func apiModelIDsKeepTheirProviderAndVendorSegments() {
    #expect(HerdrModelChoice.apiModelID(" openrouter/deepseek/deepseek-chat ") == "openrouter/deepseek/deepseek-chat")
    #expect(HerdrModelChoice.apiModelID("custom/qwen-coder") == "custom/qwen-coder")
    #expect(HerdrModelChoice.apiModelID("model without provider") == nil)
    #expect(HerdrModelChoice.apiModelID("openrouter/") == nil)
}

@Test @MainActor func theWizardSaveRejectsUnavailableAssignmentsBeforeWriting() throws {
    let store = wizardStore()
    let server = boxServer
    var main = HerdrMainBotDraft()
    main.begin(offer: serverOffer, bots: [])
    main.name = "Ada"
    var signedOut = readyWizardAIs[0]
    signedOut.state = .signedOut(canSignIn: true)
    var failed = readyWizardAIs[1]
    failed.state = .failed("Account lookup failed.")

    #expect(throws: AppStore.SetupCommitError.nothingChosen) {
        try store.commitSetupWizard(server: server, key: "key", main: main, more: [],
                                    offer: serverOffer, aiRows: [signedOut, readyWizardAIs[1]])
    }
    #expect(throws: AppStore.SetupCommitError.nothingChosen) {
        try store.commitSetupWizard(server: server, key: "key", main: main, more: [programTwo],
                                    offer: serverOffer, aiRows: [readyWizardAIs[0], failed])
    }
    #expect(store.bots.isEmpty && store.defaults.string(forKey: HerdrServer.listKey) == nil)

    let imported = Bot(name: "Imported", backend: .herdr)
    imported.grokSourceID = "source"
    store.bots = [imported]
    main.keep = imported.id
    #expect(throws: AppStore.SetupCommitError.nothingChosen) {
        try store.commitSetupWizard(server: server, key: "key", main: main, more: [],
                                    offer: serverOffer, aiRows: [signedOut, readyWizardAIs[1]])
    }
    #expect(store.defaults.string(forKey: HerdrServer.listKey) == nil)

    let retained = try store.commitSetupWizard(server: server, key: nil, main: main, more: [],
                                               offer: serverOffer, aiRows: readyWizardAIs)
    #expect(retained === imported && store.herdrTemplate(for: retained) == programOne.template)
    let kept = try store.commitSetupWizard(server: server, key: nil, main: main, more: [],
                                           offer: serverOffer, aiRows: [signedOut, readyWizardAIs[1]])
    #expect(kept === imported && store.bots.count == 1)
}

@MainActor @Test func firstTaskResumesWithoutRestoringCredentialsOrSending() throws {
    let defaults = isolatedDefaults(), keys = InMemoryKeyStore(), url = temporaryStore()
    let fresh = AppStore(storeURL: url, autoStart: false, keyStore: keys, defaults: defaults)
    #expect(FirstRun.settle(fresh) && FirstRun.resume(in: defaults).place == .local && !FirstRun.resume(in: defaults).showsResumeHint)
    defaults.set(HerdrServer.Kind.ssh.rawValue, forKey: FirstRun.routeKey)
    var flow = FirstRun.resume(in: defaults)
    #expect(flow.step == .herdr && flow.herdr == HerdrServerDraft(kind: .ssh))
    flow.herdr.key = "unsaved"
    flow.herdr.sshDestination = "deploy@box.example.com"
    flow.apply(.herdrTest(.failed("Offline")))
    #expect(!flow.herdrReady && !flow.aisReady)
    #expect(FirstRun.resume(in: defaults).herdr == HerdrServerDraft(kind: .ssh))
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer)))
    flow.apply(.advance)
    flow.apply(.aiRows([]))
    #expect(!flow.aisReady)
    flow.apply(.aiRows(readyWizardAIs))
    flow.apply(.advance)
    flow.mainBot.name = "Atlas"
    let bot = try fresh.commitSetupWizard(server: boxServer, key: nil, main: flow.mainBot, more: [],
                                          offer: serverOffer, aiRows: flow.assignmentAIRows)
    #expect(defaults.object(forKey: FirstRun.routeKey) == nil)
    #expect(bot.messages.isEmpty && fresh.drafts.text(for: bot.id).isEmpty)
    let reopened = AppStore(storeURL: url, autoStart: false, keyStore: keys, defaults: defaults)
    #expect(!FirstRun.settle(reopened))
    let existing = try #require(reopened.bots.first { $0.id == bot.id })
    #expect(existing.showsReleaseNotesExample)
    for task in FirstTask.allCases {
        reopened.draftFirstTask(task, for: existing)
        #expect(reopened.drafts.text(for: existing.id) == task.prompt && existing.messages.isEmpty)
        reopened.drafts.set("", for: existing.id)
    }
    reopened.drafts.set("my draft", for: existing.id)
    reopened.draftFirstTask(.email, for: existing)
    #expect(reopened.drafts.text(for: existing.id) == "my draft")
    existing.messages.append(ChatMessage(role: .user, content: "already sent"))
    reopened.drafts.set("", for: existing.id)
    reopened.draftFirstTask(.notes, for: existing)
    #expect(reopened.drafts.text(for: existing.id).isEmpty)
}

@MainActor @Test func setupStartButtonTracksChooseCancelAndBackCancel() async throws {
    let store = wizardStore()
    let button = SetupStartButton(configured: false) {}.defaultAppStorage(store.defaults)
    let host = NSHostingView(rootView: button)
    let initial = host.fittingSize.width
    #expect(initial > 0)
    store.defaults.set(HerdrServer.Kind.ssh.rawValue, forKey: FirstRun.routeKey)
    FirstRun.dismissed(store.defaults, hasBots: false)
    try await waitUntil { host.fittingSize.width > initial }
    var returning = FirstRun.resume(in: store.defaults)
    #expect(returning.showsResumeHint)
    returning.apply(.back)
    #expect(returning.step == .herdr && returning.place == .local && !returning.showsResumeHint)
    store.defaults.removeObject(forKey: FirstRun.routeKey)
    FirstRun.dismissed(store.defaults, hasBots: false)
    try await waitUntil { host.fittingSize.width == initial }
    #expect(FirstRun.resume(in: store.defaults).place == .local && !FirstRun.resume(in: store.defaults).canGoBack)
}

@MainActor @Test func resumeHintWrapsAtLargeSizesAndStaysGoneAfterFailedTestAndEdit() {
    let banner = SetupResumeHint().font(.system(size: 28)).lineLimit(1)
    let narrow = NSHostingView(rootView: banner.frame(width: 560 - 88))
    let wide = NSHostingView(rootView: banner.fixedSize())
    #expect(narrow.fittingSize.height > wide.fittingSize.height)
    var flow = SetupFlow(resuming: .ssh)
    #expect(flow.showsResumeHint)
    flow.herdr.sshDestination = "old.example.com"
    flow.apply(.herdrTest(.failed("Offline")))
    flow.herdr.sshDestination = "new.example.com"
    #expect(!flow.showsResumeHint && !flow.herdrReady)
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer)))
    #expect(!flow.showsResumeHint && flow.herdrReady)
}

@MainActor @Test func setupGuidanceAnnouncesAnEligibleSignedInAIWhenUnknownComesFirst() {
    var flow = SetupFlow()
    flow.apply(.pickHerdr(.ssh))
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer)))
    flow.apply(.advance)
    var unknown = readyWizardAIs[0]
    unknown.state = .unknown(canSignIn: false)
    flow.apply(.aiRows([unknown]))
    #expect(SetupAIsStep.guidance(for: flow, reading: false) == WizardCopy.aiUnverified)
    flow.apply(.aiRows([unknown, readyWizardAIs[1]]))
    #expect(flow.assignmentAIRows.map(\.id) == ["two", "one"])
    #expect(SetupAIsStep.guidance(for: flow, reading: false) == WizardCopy.quickStart(WizardCopy.suggestedName, ai: programTwo.name))
    #expect(SetupAIsStep.guidance(for: flow, reading: true) == WizardCopy.aiChecking)
    flow.apply(.aiOfferRefreshFailed)
    #expect(SetupAIsStep.guidance(for: flow, reading: false) == WizardCopy.aiRefreshFailed)
}

@Test func stepProgressStatesAndOptionalSkipFlow() {
    var flow = SetupFlow()
    #expect(SetupFlow.Step.coreSteps == [.herdr, .ais], "two steps")
    #expect(flow.progressState(for: .herdr) == .current)
    #expect(flow.progressState(for: .ais) == .upcoming)
    #expect(!flow.canSkipStep)

    flow.apply(.pickHerdr(.ssh))
    #expect(flow.progressState(for: .herdr) == .current && flow.progressState(for: .ais) == .upcoming)
    #expect(!flow.canSkipStep)

    var offerWithProjects = serverOffer
    offerWithProjects.projectServers = true
    flow.herdr.sshDestination = "box.example.com"
    flow.apply(.herdrTest(.connected(server: boxServer, key: "k", offer: offerWithProjects)))
    flow.apply(.advance)
    #expect(flow.progressState(for: .herdr) == .completed)
    #expect(flow.progressState(for: .ais) == .current)
    #expect(flow.readyAICount == 0 && flow.signedInAICount == 0)

    var unknownAI = readyWizardAIs[0]
    unknownAI.state = .unknown(canSignIn: false)
    flow.apply(.aiRows([unknownAI, readyWizardAIs[1]]))
    #expect(flow.readyAICount == 2 && flow.signedInAICount == 1)

    flow.apply(.advance)
    #expect(flow.step == .mainBot && SetupFlow.Step.coreSteps.allSatisfy { flow.progressState(for: $0) == .completed }, "the bot's own screen comes after the steps everyone goes through")
    flow.mainBot.name = "Ada"
    flow.mainBot.instructions = "Keep answers crisp."
    flow.apply(.advance)
    #expect(flow.step == .moreBots && flow.canSkipStep)
    #expect(SetupFlow.Step.coreSteps.allSatisfy { flow.progressState(for: $0) == .completed })

    flow.moreBots = ["two"]
    flow.skipOptionalStep()
    #expect(flow.step == .projects && flow.moreBots.isEmpty && flow.canSkipStep)
    #expect(SetupFlow.Step.coreSteps.allSatisfy { flow.progressState(for: $0) == .completed })

    flow.mainProjects = [HerdrBotProject(id: 1, name: "Shop", machine: "box")]
    flow.skipOptionalStep()
    #expect(flow.step == .projects && flow.mainProjects.isEmpty)
}

@Test func inlineConnectHintGuidesMalformedInputWithoutNaggingBlankFields() {
    var flow = SetupFlow()
    flow.apply(.pickHerdr(.ssh))
    #expect(flow.inlineConnectHint == nil, "blank SSH field stays quiet")

    flow.herdr.sshDestination = "   "
    #expect(flow.inlineConnectHint == nil, "whitespace-only SSH field stays quiet")

    flow.herdr.sshDestination = "box.example.com"
    #expect(flow.inlineConnectHint == nil, "valid SSH destination has no hint")

    flow.herdr.port = "not-a-port"
    #expect(flow.inlineConnectHint != nil, "invalid port shows inline hint")

    flow.apply(.herdrTest(.failed("Connection refused")))
    #expect(flow.inlineConnectHint == nil, "explicit connection failure suppresses inline hint")

    var addressFlow = SetupFlow()
    addressFlow.apply(.pickHerdr(.address))
    #expect(addressFlow.inlineConnectHint == nil, "default address field does not nag immediately")
    addressFlow.herdr.address = "not a url"
    #expect(addressFlow.inlineConnectHint != nil, "malformed address surfaces inline hint")
    addressFlow.herdr.address = "http://127.0.0.1:8787"
    addressFlow.herdr.key = "secret"
    #expect(addressFlow.inlineConnectHint == nil, "valid address with key clears inline hint")
}

@Test func managedCloudPathTransitionsCleanlyAndFallsBackToThisMacWithoutDeadEnds() {
    var flow = SetupFlow()
    #expect(!flow.managedCloudSelected && flow.managedCloudState == nil)

    flow.apply(.pickManagedCloud)
    #expect(flow.step == .herdr && flow.managedCloudSelected)
    #expect(flow.managedCloudState == ManagedHosting.defaultProvisioningState)
    #expect(flow.inlineConnectHint == nil, "managed cloud shows no manual server validation hint")
    #expect(flow.canGoBack && flow.progressState(for: .herdr) == .current)

    flow.apply(.managedCloud(.provisioning("Starting workspace…")))
    #expect(flow.managedCloudState?.isWorking == true)

    flow.apply(.managedCloud(.failed("Provisioning timed out.")))
    #expect(flow.managedCloudState == .failed("Provisioning timed out."))

    // One-click fallback to This Mac clears managed cloud state and stays on Connect ready to test/set up locally.
    flow.apply(.switchManagedCloudToLocal)
    #expect(flow.step == .herdr && !flow.managedCloudSelected && flow.managedCloudState == nil)
    #expect(flow.place == .local && flow.herdr.kind == .local)

    // Going back to This Mac resets managed cloud state cleanly.
    #expect(!flow.canGoBack)
    flow.apply(.pickManagedCloud)
    flow.apply(.back)
    #expect(flow.step == .herdr && flow.place == .local && !flow.managedCloudSelected && flow.managedCloudState == nil)

    // ManagedHosting copy stays plain and jargon-free.
    let lower = ManagedHosting.all.map { $0.lowercased() }
    for word in ["token", "mock", "keychain", "template", "terminal", "shell", "command line"] {
        #expect(!lower.contains { $0.contains(word) }, "ManagedHosting says \(word)")
    }
}

/// The short way: with an AI ready, "Your AI" can end in the chat with the suggested bot; nothing has to be typed.
@MainActor @Test func aReadyAIIsEnoughForTheFirstBot() throws {
    var flow = SetupFlow(); flow.apply(.pickHerdr(.ssh)); flow.herdr.sshDestination = "box.example.com"
    flow.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer)))
    #expect(flow.quickStart == nil)
    flow.apply(.advance)
    #expect(flow.quickStart == nil, "the AIs are still being read")
    var rows = readyWizardAIs; rows[0].state = .signedOut(canSignIn: true); rows[1].state = .signedOut(canSignIn: true)
    flow.apply(.aiRows(rows))
    #expect(flow.quickStart == nil, "no AI is signed in: no bot is promised")
    rows[1].state = .signedIn; flow.apply(.aiRows(rows))
    let start = try #require(flow.quickStart)
    #expect(start.bot == WizardCopy.suggestedName && start.ai == serverOffer.label(programTwo) && flow.step == .ais, "asking changes nothing")
    flow.apply(.advance)
    let store = wizardStore()
    let bot = try store.commitSetupWizard(server: flow.herdrServer, key: nil, main: flow.mainBot, more: flow.moreChosen, offer: flow.herdrOffer, aiRows: flow.assignmentAIRows)
    #expect(store.bots.count == 1 && bot.name == start.bot && store.herdrTemplate(for: bot) == "two")
    #expect(!store.startsHerdrHelpers(bot) && store.herdrAsksFirst(bot), "nothing is allowed that the person did not choose")
    // A server that already has bots asks which one is the main bot.
    var known = SetupFlow(); known.apply(.pickHerdr(.ssh)); known.herdr.sshDestination = "box.example.com"
    known.apply(.herdrTest(.connected(server: boxServer, key: nil, offer: serverOffer), bots: [HerdrSetupBot(id: UUID(), name: "Research", isMain: false)]))
    known.apply(.advance); known.apply(.aiRows(readyWizardAIs))
    #expect(known.aisReady && known.quickStart == nil)
}

@MainActor @Test func yourAIShowsTheNearestOneAndFoldsTheRest() {
    func row(_ id: String, _ state: HerdrAIRow.State, template: String? = nil) -> HerdrAIRow { HerdrAIRow(id: id, name: id, template: template, state: state) }
    let manual = row("a", .notInstalled(canInstall: false, how: "By hand.")), install = row("b", .notInstalled(canInstall: true, how: "")), other = row("c", .notInstalled(canInstall: true, how: ""))
    let out = row("d", .signedOut(canSignIn: true), template: "d"), signedIn = row("e", .signedIn, template: "e"), failed = row("f", .failed("No answer."))
    #expect(SetupAIsStep.split([manual, install, other]).shown.map(\.id) == ["b"], "one that can be installed here, in the server's order")
    #expect(SetupAIsStep.split([manual, install, out]).shown.map(\.id) == ["d"], "a sign-in is nearer than an installation")
    #expect(SetupAIsStep.split([install, out, signedIn, failed]).shown.map(\.id) == ["e", "f"], "what is ready and what went wrong are never folded")
    let all = [manual, install, other, out, signedIn, failed], parts = SetupAIsStep.split(all)
    #expect(Set((parts.shown + parts.others).map(\.id)) == Set(all.map(\.id)), "every AI stays reachable")
    #expect(SetupAIsStep.split([]).shown.isEmpty)
}

@Test func aStoppedServiceOnThisMacCanBeSetUpAgain() throws {
    let local = HerdrServerDraft(kind: .local), here = try #require(local.server(id: ""))
    let stopped = HerdrSetupOutcome.failed(HerdrSetupProblem.noCore.line(for: here))
    #expect(SetupView.canRepair(stopped, draft: local, installed: true))
    #expect(!SetupView.canRepair(stopped, draft: local, installed: false), "nothing of ours is on this Mac")
    #expect(!SetupView.canRepair(.failed(HerdrSetupProblem.wrongKey.line(for: here)), draft: local, installed: true), "a refused key is never set up over")
    #expect(!SetupView.canRepair(stopped, draft: HerdrServerDraft(kind: .ssh), installed: true))
}

@MainActor @Test func whatWasLeftOutComesAfterTheFirstAnswer() {
    let bot = Bot(name: "Ada", backend: .herdr)
    #expect(!AfterFirstAnswer.shows(for: bot, among: [bot]))
    bot.messages = [ChatMessage(role: .user, content: "Hello")]
    #expect(!AfterFirstAnswer.shows(for: bot, among: [bot]), "not while the answer is awaited")
    bot.messages.append(ChatMessage(role: .assistant, content: "Hello."))
    #expect(AfterFirstAnswer.shows(for: bot, among: [bot]))
    #expect(!AfterFirstAnswer.shows(for: bot, among: [bot, Bot(name: "Second", backend: .herdr)]))
    bot.messages.append(ChatMessage(role: .user, content: "More"))
    #expect(!AfterFirstAnswer.shows(for: bot, among: [bot]))
}

@Test func theFirstRunSpeaksEveryLanguage() {
    for locale in L10n.supportedLocales where locale != "en" {
        for key in ["Use a server instead", "What will be installed on this Mac", "Set up this Mac", "Connect one AI", "Start Chatting", "I don’t have an AI account", "What next?"] {
            #expect(L10n.tr(key, locale: locale) != key, "\(key) is not translated in \(locale)")
        }
        #expect(L10n.tr("Your first bot is called %@ and uses %@. You can change both later.", "Ada", "One", locale: locale).contains("Ada"))
    }
    #expect(!ManagedHosting.isAvailable || ManagedHosting.defaultProvisioningState == .readyToLaunch)
}

/// What "Set Up This Mac" agrees to is on the page itself: the parts, and the whole of what the switch allows.
@Test func theMacPageHidesNothingThePersonAgreesTo() throws {
    let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    let page = try String(contentsOf: root.appending(path: "Sources/AgentApp/Setup/SetupLocalViews.swift"), encoding: .utf8)
    let start = try #require(page.range(of: "case .offer(let hasCore):")), end = try #require(page.range(of: "case .working(let step):"))
    let offer = page[start.upperBound..<end.lowerBound]
    for part in ["serviceDetail", "coreDetail", "folderDetail", "removeLater", "detail: WizardCopy.answersDetail, isOn: $answers"] { #expect(offer.contains(part), "\(part)") }
    #expect(!offer.contains("QuietFold"), "nothing the person agrees to is folded away")
    for fact in ["bots’ folder", "run the commands", "answers yes to these two", "settings files it finds in a folder it trusts", "stays yours to answer"] {
        #expect(WizardCopy.answersDetail.contains(fact), "\(fact)")
    }
}

/// The shared rows of Settings and the first run look their words up, so a title only needs its translation.
@Test func olderSettingsAndFirstRunWordsAreTranslated() {
    let keys = SettingsLayout.entries.filter { ["Main bot", "New bots run on", "Time zone", "Dock icon", "Avatar motion", "Default models", "Connect your iPhone"].contains($0.title) }.map(\.title)
        + HerdrSettingsSection.Part.allCases.map(\.rawValue).filter { !["Bots", "Browser", "iPhone", "AIs", "Helpers"].contains($0) }
        + ["Skip for now", "More bots", "Where are your projects?", "Instructions (optional)"]
    // Words some languages spell as English does (Bots, Browser, Helpers) are left out.
    #expect(keys.count == 15)
    for locale in L10n.supportedLocales where locale != "en" {
        for key in keys where L10n.tr(key, locale: locale) == key {
            #expect(Bool(false), "\(key) is not translated in \(locale)")
        }
    }
}

@Test func theNoAccountHintIsItsOwnSentence() {
    #expect(!WizardCopy.aiNoAccountDetail.contains("%@"))
    #expect(WizardCopy.aiNoAccountDetail != WizardCopy.quickStart("%@", ai: "%@"))
}
