import Foundation
import SwiftUI
import Testing
@testable import AgentApp

// The wizard's "Your AIs" step: one row per AI the server knows, what each row offers, and when Continue opens.

private let box = HerdrServer(id: "box1", name: "Box", kind: .address, address: "http://127.0.0.1:1")
private let claude = HerdrProgram(template: "swarmhub-claude", name: "Claude Code", takesModel: true, models: [])
private let codex = HerdrProgram(template: "swarmhub-codex", name: "Codex", takesModel: true, models: [])
private let custom = HerdrProgram(template: "my-agent", name: "My agent", takesModel: false, models: [])

private func program(_ id: String, _ name: String, installed: Bool, template: String? = nil, written: Bool? = nil, canInstall: Bool? = nil) -> HerdrClient.ServerAIs.Program {
    .init(id: id, name: name, installed: installed, template: template, templateWritten: written, canInstall: canInstall, how: "Get \(name).")
}

private func account(_ state: HerdrClient.RuntimeAccount.State, signIn: Bool? = true) -> HerdrClient.RuntimeAccount {
    .init(state: state, signIn: signIn)
}

@Test func eachAIGetsTheRowItsStateCallsFor() {
    let programs = [program("claude", "Claude Code", installed: true, template: "swarmhub-claude", written: true),
                    program("codex", "Codex", installed: true, template: "swarmhub-codex", written: true),
                    program("gemini", "Gemini CLI", installed: false, template: "swarmhub-gemini", canInstall: true),
                    program("opencode", "OpenCode", installed: false, template: "swarmhub-opencode", canInstall: false),
                    program("antigravity", "Antigravity CLI", installed: true, template: "swarmhub-antigravity", written: false)]
    let offer = HerdrOffer(programs: [claude, codex, custom])
    let rows = HerdrAIRow.rows(programs: programs, offer: offer, accounts: [
        "swarmhub-claude": account(.signedIn), "swarmhub-codex": account(.signedOut), "my-agent": account(.unreported, signIn: nil)], verifiedInstall: true)
    // An older server still lists the retired Gemini CLI: it gets no row, so no install or sign-in either.
    #expect(rows.map(\.id) == ["claude", "codex", "opencode", "antigravity", "my-agent"], "the server's programs, then a template none of them is")
    #expect(rows.map(\.state) == [.signedIn, .signedOut(canSignIn: true),
                                  .notInstalled(canInstall: false, how: "Get OpenCode."), .notAdded, .unknown(canSignIn: false)])
    #expect(rows.map(\.usable) == [true, false, false, false, true])
    #expect(rows[1].canSignIn && !rows[0].canSignIn && !rows[4].canSignIn)
    // A server from before `/api/ais` and account status: a row per program it offers, which nothing can tell about.
    let older = HerdrAIRow.rows(programs: nil, offer: HerdrOffer(programs: [claude]), accounts: [:])
    #expect(older == [HerdrAIRow(id: "swarmhub-claude", name: "Claude Code", template: "swarmhub-claude", state: .unknown(canSignIn: false))])
    #expect(WizardCopy.aiState(.notInstalled(canInstall: false, how: "Get OpenCode.")) == "Not installed. Get OpenCode." && WizardCopy.aiState(.signedIn) == "Signed in")
}

@Test func continueWaitsForASignedInAIAndTheMainBotStartsOnOne() {
    var flow = SetupFlow(); flow.apply(.pickHerdr(.address)); flow.herdr.address = box.address; flow.herdr.key = "k"
    flow.apply(.herdrTest(.connected(server: box, key: "k", offer: HerdrOffer(programs: [claude, codex]))))
    #expect(flow.mainBot.template == "swarmhub-claude", "before the AIs are read, the server's first")
    flow.apply(.advance); #expect(flow.step == .ais && flow.stepIndex == 1 && !flow.aisReady)
    let signedOut = HerdrAIRow(id: "claude", name: "Claude Code", template: "swarmhub-claude", state: .signedOut(canSignIn: true))
    let notInstalled = HerdrAIRow(id: "gemini", name: "Gemini CLI", state: .notInstalled(canInstall: true, how: ""))
    flow.apply(.aiRows([signedOut, HerdrAIRow(id: "codex", name: "Codex", template: "swarmhub-codex", state: .signedOut(canSignIn: true)), notInstalled]))
    flow.apply(.advance); #expect(flow.step == .ais && !flow.aisReady, "nothing signed in, nothing installed: no Continue")
    // Codex is signed in: Continue opens, and the main bot starts on Codex rather than on the signed-out Claude Code.
    flow.apply(.aiRow(HerdrAIRow(id: "codex", name: "Codex", template: "swarmhub-codex", state: .signedIn)))
    #expect(flow.aisReady && flow.usableAIs.map(\.id) == ["codex"])
    flow.apply(.advance); #expect(flow.step == .mainBot && flow.mainBot.template == "swarmhub-codex" && flow.mainBotReady)
    // Back on the step, a signed-in Claude Code that the person picks later is kept.
    flow.apply(.back); flow.apply(.aiRow(HerdrAIRow(id: "claude", name: "Claude Code", template: "swarmhub-claude", state: .signedIn)))
    flow.selectMainProgram(claude); flow.apply(.advance)
    #expect(flow.step == .mainBot && flow.mainBot.template == "swarmhub-claude")
    // An AI that is added where nothing can tell whether it is signed in counts, after any signed-in one.
    var opencode = SetupFlow(); opencode.apply(.pickHerdr(.address)); opencode.herdr.address = box.address; opencode.herdr.key = "k"
    opencode.apply(.herdrTest(.connected(server: box, key: "k", offer: HerdrOffer(programs: [custom]))))
    opencode.apply(.advance); opencode.apply(.aiRows([HerdrAIRow(id: "my-agent", name: "My agent", template: "my-agent", state: .unknown(canSignIn: false))]))
    #expect(opencode.aisReady); opencode.apply(.advance); #expect(opencode.step == .mainBot && opencode.mainBot.template == "my-agent")
    // A row whose template the server does not offer yet (installed a moment ago) does not count until the offer is read.
    var stale = SetupFlow(); stale.apply(.pickHerdr(.address)); stale.herdr.address = box.address; stale.herdr.key = "k"
    stale.apply(.herdrTest(.connected(server: box, key: "k", offer: HerdrOffer()))); stale.apply(.advance)
    stale.apply(.aiRows([HerdrAIRow(id: "codex", name: "Codex", template: "swarmhub-codex", state: .signedIn)]))
    #expect(!stale.aisReady)
    stale.apply(.herdrTest(.connected(server: box, key: "k", offer: HerdrOffer(programs: [codex]))))
    #expect(stale.step == .ais && stale.aisReady, "reading the offer again on the step keeps the step")
}

@MainActor @Test func theStepReadsEachAIAndItsAccountFromTheServer() async throws {
    let calls = LockedTrace()
    let served = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        calls.add(path)
        switch path {
        case "/api/ais":
            return (200, ["verified_install": true, "programs": [
                ["id": "claude", "name": "Claude", "installed": true, "template": "swarmhub-claude", "template_written": true, "how": "Install Claude Code."],
                ["id": "codex", "name": "Codex", "installed": true, "template": "swarmhub-codex", "template_written": true, "how": "Install Codex."],
                ["id": "gemini", "name": "Gemini", "installed": false, "template": "swarmhub-gemini", "template_written": false, "can_install": true, "how": "Install Gemini CLI."],
                ["id": "antigravity", "name": "Gemini", "installed": false, "template": "swarmhub-antigravity", "template_written": false, "can_install": false, "how": "Install Antigravity CLI."]]] as [String: Any])
        case "/api/runtime-account/swarmhub-claude": return (200, ["state": "signed_in", "billing": "Subscription · Max", "sign_in": true])
        case "/api/runtime-account/swarmhub-codex": return (200, ["state": "signed_out", "sign_in": true])
        default: return (404, ["error": "not found"])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.herdrClientSetup = { $0.session = served.session }
    let server = HerdrServer(id: "box1", name: "Box", kind: .address, address: "http://\(served.host)")
    let rows = await store.readServerAIs(on: server, key: "k", offer: HerdrOffer(programs: [claude, codex]))
    // An older server still lists the retired Gemini CLI: it gets no row.
    #expect(rows.map(\.state) == [.signedIn, .signedOut(canSignIn: true), .notInstalled(canInstall: false, how: "Install Antigravity CLI.")])
    #expect(!calls.read().contains("/api/runtime-account/swarmhub-antigravity"), "an AI that is not installed has no account to read")
}

@Test func onboardingOffersVerifiedInstallAndKeepsManualSetupAvailable() {
    let providers = [
        program("claude", "Claude", installed: false, canInstall: true),
        program("codex", "Codex", installed: false, canInstall: true),
        program("opencode", "OpenCode", installed: false, canInstall: true),
        program("antigravity", "Antigravity", installed: false, canInstall: false),
    ]
    let rows = HerdrAIRow.rows(programs: providers, offer: nil, accounts: [:], verifiedInstall: true)
    #expect(rows.map(\.state) == zip(providers, [true, true, true, false]).map {
        .notInstalled(canInstall: $0.1, how: $0.0.how)
    })
    let older = HerdrAIRow.rows(programs: providers, offer: nil, accounts: [:])
    for row in older {
        guard case .notInstalled(let canInstall, let how) = row.state else {
            Issue.record("Expected guided installation for \(row.name)")
            continue
        }
        #expect(!canInstall && !how.isEmpty)
    }
}

@Test func onboardingGatesRegistrationAndPreparationAndExplainsLegacyInstall() {
    var registered = program("codex", "Codex", installed: true, template: codex.template, written: true)
    registered.preparationNeeded = true
    let unregistered = program("claude", "Claude", installed: true, template: claude.template, written: false)
    let missing = program("opencode", "OpenCode", installed: false, canInstall: true)
    let offer = HerdrOffer(programs: [codex])
    let providers = [registered, unregistered, missing]

    let readOnly = HerdrAIRow.rows(programs: providers, offer: offer, accounts: [:])
    #expect(readOnly.count == 3)
    #expect(readOnly.allSatisfy { $0.needsWorkspaceUpdate })
    #expect(readOnly.allSatisfy { !$0.canAdd })
    #expect(!readOnly[0].usable)

    let capable = HerdrAIRow.rows(programs: providers, offer: offer, accounts: [:], verifiedInstall: true, canAdd: true)
    #expect(capable[0].canAdd && capable[0].needsPreparationRetry)
    #expect(capable[1].canAdd && capable[1].state == .notAdded)
    #expect(capable[2].state == .notInstalled(canInstall: true, how: missing.how))

    let missingAdd = capable.map { $0.blocking([.add]) }
    #expect(!missingAdd[0].usable && !missingAdd[0].canAdd && missingAdd[0].needsWorkspaceUpdate)
    #expect(!missingAdd[1].canAdd && missingAdd[1].needsWorkspaceUpdate)
    #expect(missingAdd[2].state == capable[2].state)

    let missingInstall = capable.map { $0.blocking([.install]) }
    #expect(missingInstall[2].state == .notInstalled(canInstall: false, how: missing.how))
    #expect(missingInstall[2].needsWorkspaceUpdate && missingInstall[1].canAdd)
    #expect(HerdrClient.Failure.http(404, "").isMissingAIMutationRoute)
    #expect(HerdrClient.Failure.http(405, "").isMissingAIMutationRoute)
    #expect(!HerdrClient.Failure.http(409, "").isMissingAIMutationRoute)
}

@Test(arguments: [404, 500, 200])
@MainActor func templateOnlyOnboardingOffersUpdateForMissingInventory(status: Int) async throws {
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais": (status, ["programs": []])
        case "/api/runtime-account/swarmhub-codex": (200, ["state": "signed_in"])
        default: (404, [:])
        }
    }
    let offer = HerdrOffer(programs: [codex])
    let rows = await fixture.store.readServerAIs(on: fixture.server, key: "key", offer: offer)
    let row = try #require(rows.first)
    #expect(rows.count == 1 && row.template == codex.template)
    #expect(row.usable == (status != 500))
    #expect(row.needsWorkspaceUpdate == (status == 404))

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = fixture.server.address
    flow.herdr.key = "key"
    flow.apply(.herdrTest(.connected(server: fixture.server, key: "key", offer: offer)))
    flow.apply(.advance)
    flow.apply(.aiRows(rows))
    #expect(flow.aisReady == (status != 500))
    let step = SetupAIsStep(flow: .constant(flow), install: { _ in }, add: { _ in }, signIn: { _ in }, again: {})
    try await withMountedBlock(step, fixture: fixture) { host in
        let text = try await mountedText(host)
        #expect(text.contains("Codex"))
        #expect(text.contains("Signed in") == (status != 500))
        #expect(text.contains("Software Update") == (status == 404))
    }
}

@Test(arguments: [HerdrClient.RuntimeAccount.State.signedIn, .unreported])
@MainActor func incompleteCodexPreparationBlocksOnboardingUntilRetrySucceeds(accountState: HerdrClient.RuntimeAccount.State) async throws {
    let offer = HerdrOffer(programs: [codex, claude])
    let accounts = [codex.template: Optional(account(accountState)), claude.template: Optional(account(.signedOut))]
    var installed = program("codex", "Codex", installed: true, template: codex.template, written: true)
    installed.preparationNeeded = true
    let partial = HerdrLocalReport.FirstTime(id: "codex", done: false,
        what: "Standard hooks prepared.", why: "Workspace approval hooks could not be saved.")
    let initialRows = HerdrAIRow.rows(programs: [installed], offer: offer, accounts: accounts, canAdd: true)
    var row = try #require(initialRows.first)
    row.recordPreparation(.init(programs: [installed], preparation: [partial]))

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = box.address
    flow.herdr.key = "k"
    flow.apply(.herdrTest(.connected(server: box, key: "k", offer: offer)))
    flow.apply(.advance)
    flow.apply(.aiRows(initialRows))
    flow.apply(.aiRow(row))
    flow.apply(.aiRows(initialRows))
    #expect(flow.usableAIs.isEmpty && !flow.aisReady)
    #expect(flow.aiRows?.first?.preparation == [partial])
    #expect(flow.mainBot.template.isEmpty)
    flow.apply(.advance)
    #expect(flow.step == .ais)

    var saved = SetupFlow(saved: box)
    let existing = HerdrSetupBot(id: UUID(), name: "Existing", isMain: true, template: codex.template)
    saved.apply(.herdrTest(.connected(server: box, key: "k", offer: offer), bots: [existing]))
    saved.apply(.aiRows(initialRows))
    #expect(saved.step == .ais && !saved.aisReady && !saved.mainBotReady)

    let fixture = ServerFixture { _ in (404, [:]) }
    let step = SetupAIsStep(flow: .constant(flow), install: { _ in }, add: { _ in }, signIn: { _ in }, again: {})
    try await withMountedBlock(step, fixture: fixture) { host in
        let text = try await mountedText(host)
        #expect(text.contains("Codex preparation is incomplete."))
        #expect(text.contains("Standard hooks prepared."))
        #expect(text.contains("Workspace approval hooks could not be saved."))
        #expect(text.contains("Retry preparation"))
    }

    let legacyRows = HerdrAIRow.rows(programs: nil, offer: offer, accounts: accounts, missingInventoryRoute: true)
    flow.apply(.aiRows(legacyRows))
    #expect(flow.aiRows?.first?.needsWorkspaceUpdate == true)
    #expect(flow.aiRows?.first?.usable == false)
    #expect(flow.aiRows?.first?.preparation == [partial])

    let other = HerdrAIRow(id: "claude", name: "Claude", template: claude.template, state: .signedIn)
    flow.apply(.aiRows([row, other]))
    flow.apply(.advance)
    #expect(flow.step == .mainBot && flow.mainBot.template == claude.template)
    #expect(flow.mainPrograms.map(\.template) == [claude.template])
    flow.selectMainProgram(codex)
    #expect(flow.mainBot.template == claude.template)
    flow.mainBot.template = codex.template
    #expect(!flow.mainBotReady)
    flow.apply(.back)

    installed.preparationNeeded = false
    let success = HerdrLocalReport.FirstTime(id: "codex", done: true, what: "Both hook modes prepared.")
    row.recordPreparation(.init(programs: [installed], preparation: [success]))
    flow.apply(.aiRow(row))
    flow.apply(.aiRows(HerdrAIRow.rows(programs: [installed], offer: offer, accounts: accounts, canAdd: true)))
    #expect(flow.aiRows?.first?.preparation == [success])
    #expect(flow.aiRows?.first?.needsPreparationRetry == false)
    #expect(flow.usableAIs.first?.id == "codex" && flow.aisReady)
    flow.apply(.advance)
    #expect(flow.step == .mainBot && flow.mainBot.template == codex.template && flow.mainBotReady)
}

@Test func grokAndSavedWizardShareTheAIReadinessGate() throws {
    let offer = HerdrOffer(programs: [codex, claude], workspaceRoot: "/workspace")
    let outcome = HerdrSetupOutcome.connected(server: box, key: "key", offer: offer)
    let blocked = HerdrAIRow(id: "codex", name: "Codex", template: codex.template,
                             state: .signedIn, preparationNeeded: true)
    let ready = HerdrAIRow(id: "claude", name: "Claude", template: claude.template, state: .signedIn)
    var flow = SetupFlow(saved: box)
    flow.apply(.herdrTest(outcome))
    #expect(!flow.mainBotReady && flow.grokDestination == nil)
    flow.apply(.aiRows([blocked]))
    #expect(flow.step == .ais && !flow.aisReady && flow.grokDestination == nil)
    flow.apply(.aiRows([blocked, ready]))
    var destination = try #require(flow.grokDestination)
    #expect(destination.testedHost == box && destination.offer.workspaceRoot == "/workspace")
    #expect(destination.offer.programs == [claude])
    destination.templates["imported"] = codex.template
    #expect(destination.program(for: "imported") == claude)
    flow.apply(.advance)
    #expect(flow.step == .mainBot && flow.mainBotReady && flow.mainBot.template == claude.template)
    #expect(flow.mainPrograms == [claude] && flow.moreChoices.isEmpty)

    var connect = SetupFlow(saved: box)
    connect.apply(.herdrTest(.failed("Connect again")))
    connect.apply(.herdrTest(outcome))
    #expect(connect.step == .herdr && connect.herdrReady && connect.grokDestination == nil)
}

@Test @MainActor func wizardRetriesOfferAfterCompletedInstallWithoutRepeatingIt() async throws {
    let calls = LockedTrace()
    let fixture = ServerFixture { request in
        let absent = request.url?.path == "/api/ais" && !calls.read().contains("install")
        let provider: [String: Any] = [
            "id": "codex", "name": "Codex", "installed": !absent, "template_written": !absent,
            "can_install": absent, "preparation_needed": false, "how": "",
        ]
        switch request.url?.path {
        case "/api/ais/codex/install":
            calls.add("install")
            return (200, ["programs": [provider], "preparation": [["id": "codex", "done": true, "what": "Codex prepared."]]])
        case "/api/workspace":
            calls.add("offer")
            if calls.read() == ["install", "offer"] { return (503, ["error": "Temporarily unavailable"]) }
            return (200, ["core": "fixture", "agents": [], "templates": [["name": "swarmhub-codex"]]] as [String: Any])
        case "/api/ais": return (200, ["can_add_ai": true, "verified_install": true, "programs": [provider]])
        case "/api/runtime-account/swarmhub-codex": return (200, ["state": "signed_in"])
        default: return (404, [:])
        }
    }
    var flow = SetupFlow()
    flow.connectToSaved(fixture.server)
    let server = try #require(flow.herdr.server(id: fixture.server.id))
    flow.apply(.herdrTest(.connected(server: server, key: nil, offer: HerdrOffer())))
    flow.apply(.advance)
    flow.apply(.aiRows(await fixture.store.readServerAIs(on: server, key: nil, offer: flow.herdrOffer)))

    try await withMountedBlock(SetupView(preset: flow), fixture: fixture, size: CGSize(width: 620, height: 640)) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Check Again") == true }
        try clickMountedButton(WizardCopy.aiInstall, in: host)
        try await waitUntil { (try? await mountedText(host))?.contains("verify the result on the server") == true }
        #expect(calls.read() == ["install", "offer"])
        try clickMountedButton(WizardCopy.aiAgain, in: host)
        try await waitUntil { (try? await mountedText(host))?.contains("Signed in") == true }
        let text = try await mountedText(host)
        #expect(text.contains("Codex prepared.") && !text.contains("verify the result on the server"))
        #expect(calls.read() == ["install", "offer", "offer"])
    }
}

@Test func newerInventoryClearsOnlySupersededCodexFailureDetailsInWizard() throws {
    let offer = HerdrOffer(programs: [codex])
    let accounts = [codex.template: Optional(account(.signedIn))]
    var installed = program("codex", "Codex", installed: true, template: codex.template, written: true)
    installed.preparationNeeded = true
    let completed = HerdrLocalReport.FirstTime(id: "trust", done: true, what: "Workspace trust recorded.")
    let failed = HerdrLocalReport.FirstTime(id: "probe", done: false, why: "Codex probe failed.")
    var flow = SetupFlow(saved: box)
    flow.apply(.herdrTest(.connected(server: box, key: nil, offer: offer)))
    let incomplete = HerdrAIRow.rows(programs: [installed], offer: offer, accounts: accounts, canAdd: true)
    flow.apply(.aiRows(incomplete))
    var row = try #require(incomplete.first)
    row.recordPreparation(.init(programs: [installed], preparation: [completed, failed]))
    flow.apply(.aiRow(row))
    flow.apply(.aiRows(incomplete))
    #expect(flow.aiRows?.first?.preparation == [completed, failed] && !flow.aisReady)
    installed.preparationNeeded = false
    flow.apply(.aiRows(HerdrAIRow.rows(programs: [installed], offer: offer, accounts: accounts, canAdd: true)))
    #expect(flow.aiRows?.first?.preparation == [completed] && flow.aisReady)
    #expect(flow.grokDestination?.offer.programs == [codex])
}

@Test(arguments: [HerdrAIRow.State.signedOut(canSignIn: true), .failed("Account lookup failed.")])
func savedWizardValidatesTheExplicitProviderAndAdditionalChoices(state: HerdrAIRow.State) {
    let offer = HerdrOffer(programs: [codex, claude])
    let outcome = HerdrSetupOutcome.connected(server: box, key: "key", offer: offer)
    let ready = HerdrAIRow(id: "codex", name: "Codex", template: codex.template, state: .signedIn)
    var selected = HerdrAIRow(id: "claude", name: "Claude", template: claude.template, state: .signedIn)
    var flow = SetupFlow(saved: box)
    flow.apply(.herdrTest(outcome))
    flow.apply(.aiRows([ready, selected]))
    flow.selectMainProgram(claude)
    #expect(flow.mainBot.template == claude.template && flow.mainBotReady)

    selected.state = state
    flow.apply(.herdrTest(outcome))
    flow.apply(.aiRows([ready, selected]))
    #expect(flow.aisReady && flow.step == .mainBot && !flow.mainBotReady)
    #expect(flow.mainBot.template == claude.template && flow.mainPrograms == [codex])

    flow.selectMainProgram(codex)
    flow.moreBots = [claude.template]
    #expect(flow.mainBotReady && flow.moreChoices.isEmpty && flow.moreChosen.isEmpty)

    let existing = HerdrSetupBot(id: UUID(), name: "Existing", isMain: true, template: claude.template)
    flow.apply(.herdrTest(outcome, bots: [existing]))
    #expect(flow.keptMainBot == existing && flow.mainBotReady)

    var imported = existing
    imported.needsFirstConnection = true
    flow.apply(.herdrTest(outcome, bots: [imported]))
    flow.mainBot.template = claude.template
    #expect(flow.keptMainBot == imported && !flow.mainBotReady)
}

@Test func codexPreparationSurvivesMissingRowsAndFieldsOnlyWithinOneWorkspace() throws {
    let offer = HerdrOffer(programs: [codex], workspaceRoot: "/one")
    var installed = program("codex", "Codex", installed: true, template: codex.template, written: true)
    let accounts = [codex.template: Optional(account(.signedIn))]
    let failed = HerdrLocalReport.FirstTime(id: "codex", done: false, why: "Codex probe failed.")
    let initial = HerdrAIRow.rows(programs: [installed], offer: offer, accounts: accounts, canAdd: true)
    var row = try #require(initial.first)
    row.recordPreparation(.init(programs: [], preparation: [failed]))
    var flow = SetupFlow(saved: box)
    flow.apply(.herdrTest(.connected(server: box, key: "key", offer: offer)))
    flow.apply(.aiRows(initial))
    flow.apply(.aiRow(row))
    flow.apply(.aiRows(nil))
    flow.apply(.aiRows([]))
    flow.apply(.aiRows(HerdrAIRow.rows(programs: [], offer: offer, accounts: accounts)))
    #expect(flow.aiRows?.first?.preparation == [failed] && !flow.mainBotReady)
    flow.apply(.aiRows(initial))
    #expect(flow.aiRows?.first?.preparation == [failed] && flow.aiRows?.first?.needsPreparationRetry == true)

    var newWorkspace = flow
    let differentOffer = HerdrOffer(programs: [codex], workspaceRoot: "/two")
    newWorkspace.apply(.herdrTest(.connected(server: box, key: "key", offer: differentOffer)))
    newWorkspace.apply(.aiRows(initial))
    #expect(newWorkspace.aiRows?.first?.usable == true && newWorkspace.aiRows?.first?.preparation == [])

    flow.apply(.back)
    flow.connectToSaved(box)
    flow.apply(.herdrTest(.connected(server: box, key: "key", offer: offer)))
    flow.apply(.aiRows(initial))
    #expect(flow.aiRows?.first?.usable == true && flow.aiRows?.first?.preparation == [])

    installed.preparationNeeded = false
    row.recordPreparation(.init(programs: [installed]))
    #expect(row.usable && row.preparation.isEmpty)
}

@Test func settingsAIsSignInEligibilityAndCheckInstallationFeedback() {
    #expect(HerdrServerAIsBlock.showsDirectSignIn(for: account(.signedOut, signIn: true)))
    #expect(!HerdrServerAIsBlock.showsDirectSignIn(for: account(.signedOut, signIn: false)))
    #expect(!HerdrServerAIsBlock.showsDirectSignIn(for: account(.signedIn, signIn: true)))
    #expect(HerdrServerAIsBlock.showsDirectSignIn(for: account(.unreported, signIn: true)))
    #expect(!HerdrServerAIsBlock.showsDirectSignIn(for: nil))

    let missing = program("antigravity", "Antigravity CLI", installed: false, canInstall: false)
    let missingResult = HerdrServerAIsBlock.checkInstallationResult(for: missing, inventory: .init(programs: [missing]), serverName: "Server")
    #expect(!missingResult.found && missingResult.message.contains("was not found on Server’s workspace PATH yet."))

    let unusable = HerdrClient.ServerAIs.Program(id: "antigravity", name: "Antigravity CLI", installed: false,
                                                 how: "The workspace found an executable that could not report a supported version.")
    let unusableResult = HerdrServerAIsBlock.checkInstallationResult(for: missing, inventory: .init(programs: [unusable]), serverName: "Server")
    #expect(!unusableResult.found && unusableResult.message.contains("could not report a supported version"))

    let found = program("antigravity", "Antigravity CLI", installed: true, template: "swarmhub-antigravity", written: false)
    let foundResult = HerdrServerAIsBlock.checkInstallationResult(for: missing, inventory: .init(programs: [found]), serverName: "Server")
    #expect(foundResult.found && foundResult.message == "Antigravity CLI was detected on Server.")

    let oneClick = HerdrAIRow.rows(programs: [program("antigravity", "Gemini", installed: false, canInstall: true)], offer: nil, accounts: [:], verifiedInstall: true)
    #expect(oneClick.first?.state == .notInstalled(canInstall: true, how: "Get Gemini."))
}

@Test(arguments: ["codex", "claude", "antigravity", "gemini", "opencode"]) func managedAccountInventoryAndRequestPayload(provider: String) throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let prefix = provider == "antigravity" ? "agy" : provider
    let body = Data("""
    {"programs":[{"id":"\(provider)","name":"\(provider)","installed":true,"how":"",
      "supports_multiple_accounts":true,"accounts":[{"id":"123456abcdef","program":"\(provider)",
      "label":"Work","template_name":"swarmhub-\(prefix)-123456abcdef","sign_in_status":"signed_out"}]}]}
    """.utf8)
    let inventory = try decoder.decode(HerdrClient.ServerAIs.self, from: body)
    let program = try #require(inventory.programs.first)
    let account = try #require(program.accounts?.first)
    #expect(program.supportsMultipleAccounts == true)
    #expect(account.label == "Work")
    #expect(account.templateName == "swarmhub-\(prefix)-123456abcdef")
    #expect(account.signInStatus == "signed_out")
    let payload = try JSONEncoder().encode(HerdrClient.ServerAIs.AccountLabel(label: "Work 2"))
    #expect(try JSONDecoder().decode([String: String].self, from: payload) == ["label": "Work 2"])
}

@Test func managedAccountPickerPreservesLabelsAndKeepsLegacyGeminiRetired() throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    for (program, harness) in [("gemini", "Gemini CLI"), ("antigravity", "Antigravity CLI"),
                               ("opencode", "OpenCode"), ("claude", "Claude Code"), ("codex", "Codex")] {
        let prefix = program == "antigravity" ? "agy" : program
        let data = Data("""
        [{"name":"swarmhub-\(program)","runtime":{"harness":"\(harness)"}},
         {"name":"swarmhub-\(prefix)-123456abcdef","runtime":{"harness":"\(harness)",
         "display_name":"\(harness) (Work)","managed_account_id":"123456abcdef"}}]
        """.utf8)
        let templates = try decoder.decode([HerdrClient.Template].self, from: data)
        let offered = HerdrRetiredProgram.offered(templates)
        #expect(offered.count == (program == "gemini" ? 1 : 2))
        #expect(offered.last?.programName == "\(harness) (Work)")
    }
}

@Test func managedAccountNeedsLiveConfirmationOfSignIn() {
    let account = HerdrClient.ServerAIs.ManagedAccount(
        id: "123456abcdef", program: "claude", label: "Work",
        templateName: "swarmhub-claude-123456abcdef", signInStatus: "signed_in")
    #expect(account.displayState(live: nil) == .unreported)
    #expect(account.displayState(live: .init(state: .unreported)) == .unreported)
    #expect(account.displayState(live: .init(state: .signedOut)) == .signedOut)
    #expect(account.displayState(live: .init(state: .signedIn)) == .signedIn)
}

@Test func cliVersionFieldsAndUpdateReceiptDecodeFromInventoryJSON() throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let payload = Data("""
    {
      "can_add_ai": true,
      "verified_install": true,
      "can_update_ai": true,
      "programs": [
        {
          "id": "codex",
          "name": "Codex",
          "installed": true,
          "installed_version": "0.177.3",
          "latest_version": "0.179.0",
          "update_available": true,
          "can_update": true,
          "template": "swarmhub-codex",
          "template_written": true,
          "how": ""
        },
        {
          "id": "antigravity",
          "name": "Gemini",
          "installed": true,
          "installed_version": "1.6.1",
          "latest_version": null,
          "update_available": false,
          "can_update": true,
          "template": "swarmhub-antigravity",
          "template_written": true,
          "how": ""
        }
      ],
      "update": {
        "id": "codex",
        "previous_version": "0.177.3",
        "installed_version": "0.179.0",
        "updated": true,
        "message": "Updated Codex from 0.177.3 to 0.179.0. Active bot sessions were not interrupted."
      }
    }
    """.utf8)
    let inventory = try decoder.decode(HerdrClient.ServerAIs.self, from: payload)
    #expect(inventory.canUpdateAi == true)
    let codexProg = try #require(inventory.programs.first(where: { $0.id == "codex" }))
    #expect(codexProg.installedVersion == "0.177.3")
    #expect(codexProg.latestVersion == "0.179.0")
    #expect(codexProg.updateAvailable == true)
    #expect(codexProg.canUpdate == true)

    let agyProg = try #require(inventory.programs.first(where: { $0.id == "antigravity" }))
    #expect(agyProg.installedVersion == "1.6.1")
    #expect(agyProg.latestVersion == nil)
    #expect(agyProg.updateAvailable == false)

    let receipt = try #require(inventory.update)
    #expect(receipt.id == "codex")
    #expect(receipt.previousVersion == "0.177.3")
    #expect(receipt.installedVersion == "0.179.0")
    #expect(receipt.updated == true)
    #expect(receipt.message.contains("Active bot sessions were not interrupted"))
}

@Test func cliUpdateStateTransitionsPreserveSignInAndGateMutationWorking() throws {
    var prog = program("codex", "Codex", installed: true, template: codex.template, written: true)
    prog.installedVersion = "0.177.3"
    prog.latestVersion = "0.179.0"
    prog.updateAvailable = true
    prog.canUpdate = true

    let rows = HerdrAIRow.rows(
        programs: [prog],
        offer: HerdrOffer(programs: [codex]),
        accounts: [codex.template: account(.signedIn)],
        verifiedInstall: true,
        canAdd: true,
        canUpdateAi: true
    )
    var row = try #require(rows.first)
    #expect(row.installedVersion == "0.177.3")
    #expect(row.latestVersion == "0.179.0")
    #expect(row.updateAvailable == true)
    #expect(row.canStartUpdate == true)
    #expect(row.blocking([.update]).canStartUpdate == false)

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = box.address
    flow.herdr.key = "k"
    flow.apply(.herdrTest(.connected(server: box, key: "k", offer: HerdrOffer(programs: [codex]))))
    flow.apply(.advance)
    flow.apply(.aiRows([row]))
    #expect(flow.aisReady && !flow.aiMutationWorking)

    row.beginUpdate()
    flow.apply(.aiRow(row))
    #expect(row.isUpdating && !row.canStartUpdate)
    #expect(flow.aiMutationWorking && !flow.aisReady)

    row.failUpdate("Permission denied.")
    flow.apply(.aiRow(row))
    #expect(row.state == .signedIn)
    #expect(row.updateStatus == .failed("Permission denied."))
    #expect(!flow.aiMutationWorking && flow.aisReady)
    #expect(row.canStartUpdate)

    var updatedProg = prog
    updatedProg.installedVersion = "0.179.0"
    updatedProg.latestVersion = "0.179.0"
    updatedProg.updateAvailable = false
    let receipt = HerdrClient.ServerAIs.UpdateReceipt(
        id: "codex",
        previousVersion: "0.177.3",
        installedVersion: "0.179.0",
        updated: true,
        message: "Updated Codex from 0.177.3 to 0.179.0."
    )
    row.applyUpdateResult(.init(programs: [updatedProg], canUpdateAi: true, update: receipt))
    flow.apply(.aiRow(row))
    #expect(row.installedVersion == "0.179.0")
    #expect(row.updateAvailable == false)
    #expect(row.updateStatus == .updated("Updated Codex from 0.177.3 to 0.179.0."))
    #expect(flow.aisReady)
}

@Test @MainActor func serverAICLIUpdateClientRefreshesInstalledVersionAndHandlesErrors() async throws {
    let calls = LockedTrace()
    let served = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        let query = request.url?.query ?? ""
        calls.add(query.isEmpty ? path : "\(path)?\(query)")
        switch path {
        case "/api/ais":
            let updated = calls.read().contains("/api/ais/codex/update")
            let provider: [String: Any] = [
                "id": "codex",
                "name": "Codex",
                "installed": true,
                "installed_version": updated ? "0.179.0" : "0.177.3",
                "latest_version": "0.179.0",
                "update_available": !updated,
                "can_update": true,
                "template": "swarmhub-codex",
                "template_written": true,
                "preparation_needed": false,
                "how": "",
            ]
            return (200, ["can_add_ai": true, "verified_install": true, "can_update_ai": true, "programs": [provider]])
        case "/api/ais/codex/update":
            let provider: [String: Any] = [
                "id": "codex",
                "name": "Codex",
                "installed": true,
                "installed_version": "0.179.0",
                "latest_version": "0.179.0",
                "update_available": false,
                "can_update": true,
                "template": "swarmhub-codex",
                "template_written": true,
                "preparation_needed": false,
                "how": "",
            ]
            return (200, [
                "can_add_ai": true,
                "verified_install": true,
                "can_update_ai": true,
                "programs": [provider],
                "update": [
                    "id": "codex",
                    "previous_version": "0.177.3",
                    "installed_version": "0.179.0",
                    "updated": true,
                    "message": "Updated Codex from 0.177.3 to 0.179.0. Active bot sessions were not interrupted.",
                ],
            ])
        case "/api/ais/claude/update":
            return (409, ["error": "Could not update Claude Code: network unreachable.", "kind": "ai_update"])
        case "/api/runtime-account/swarmhub-codex":
            return (200, ["state": "signed_in", "sign_in": true])
        default:
            return (404, ["error": "not found"])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.herdrClientSetup = { $0.session = served.session }
    let server = HerdrServer(id: "box1", name: "Box", kind: .address, address: "http://\(served.host)")
    let offer = HerdrOffer(programs: [codex])

    let rows = await store.readServerAIs(on: server, key: "k", offer: offer, refresh: true)
    #expect(calls.read().contains("/api/ais?refresh=1"))
    var row = try #require(rows.first)
    #expect(row.installedVersion == "0.177.3")
    #expect(row.latestVersion == "0.179.0")
    #expect(row.updateAvailable == true)
    #expect(row.canStartUpdate == true)

    let client = try store.herdrClient(for: server, token: "k")
    row.beginUpdate()
    let answer = try await client.updateServerAI(row.id)
    row.applyUpdateResult(answer)
    #expect(calls.read().contains("/api/ais/codex/update"))
    #expect(row.installedVersion == "0.179.0")
    #expect(row.updateAvailable == false)
    #expect(row.updateStatus == .updated("Updated Codex from 0.177.3 to 0.179.0. Active bot sessions were not interrupted."))

    do {
        _ = try await client.updateServerAI("claude")
        Issue.record("Expected HTTP 409 failure for claude update")
    } catch {
        var failedRow = row
        failedRow.failUpdate(error.localizedDescription)
        #expect(failedRow.state == .signedIn)
        guard case .failed(let message) = failedRow.updateStatus else {
            Issue.record("Expected failed update status")
            return
        }
        #expect(message.contains("network unreachable"))
    }
}

@Test @MainActor func setupAIRowDoesNotDuplicateUpdatingTextWhileUpdating() async throws {
    var prog = program("codex", "Codex", installed: true, template: codex.template, written: true)
    prog.installedVersion = "0.177.3"
    prog.latestVersion = "0.179.0"
    prog.updateAvailable = true
    prog.canUpdate = true
    var row = try #require(HerdrAIRow.rows(
        programs: [prog],
        offer: HerdrOffer(programs: [codex]),
        accounts: [codex.template: account(.signedIn)],
        verifiedInstall: true,
        canAdd: true,
        canUpdateAi: true
    ).first)
    row.beginUpdate()

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = box.address
    flow.herdr.key = "k"
    flow.apply(.herdrTest(.connected(server: box, key: "k", offer: HerdrOffer(programs: [codex]))))
    flow.apply(.advance)
    flow.apply(.aiRows([row]))

    let fixture = ServerFixture { _ in (404, [:]) }
    let step = SetupAIsStep(flow: .constant(flow), install: { _ in }, add: { _ in }, signIn: { _ in }, again: {})
    try await withMountedBlock(step, fixture: fixture) { host in
        let text = try await mountedText(host)
        let updatingCount = text.components(separatedBy: "Updating").count - 1
        #expect(updatingCount == 1, "expected a single Updating label, got \(updatingCount) in: \(text)")
    }
}

@Test @MainActor func herdrServerAIsBlockSurfacesSoftwareUpdateOnMissingUpdateRouteAndRequiresExplicitCanUpdate() async throws {
    let calls = LockedTrace()
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais":
            return (200, [
                "can_add_ai": true,
                "verified_install": true,
                "can_update_ai": true,
                "programs": [
                    [
                        "id": "codex",
                        "name": "Codex",
                        "installed": true,
                        "installed_version": "0.177.3",
                        "latest_version": "0.179.0",
                        "update_available": true,
                        "can_update": true,
                        "template": "swarmhub-codex",
                        "template_written": true,
                        "preparation_needed": false,
                        "how": "",
                    ],
                    [
                        "id": "claude",
                        "name": "Claude",
                        "installed": true,
                        "installed_version": "2.1.239",
                        "latest_version": "2.1.353",
                        "update_available": true,
                        "template": "swarmhub-claude",
                        "template_written": true,
                        "how": "",
                    ],
                ],
            ] as [String: Any])
        case "/api/ais/codex/update":
            calls.add("update-codex")
            return (404, ["error": "not found"])
        case "/api/workspace":
            return (200, ["agents": [], "templates": [["name": "swarmhub-codex"], ["name": "swarmhub-claude"]]] as [String: Any])
        case "/api/runtime-account/swarmhub-codex", "/api/runtime-account/swarmhub-claude":
            return (200, ["state": "signed_in", "sign_in": true] as [String: Any])
        default:
            return (404, [:])
        }
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture, size: CGSize(width: 640, height: 640)) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Update available") == true }
        let before = try await mountedText(host)
        #expect(!before.contains("Software Update"))
        try clickMountedButton("Update", in: host)
        try await waitUntil { (try? await mountedText(host))?.contains("Software Update") == true }
        #expect(calls.read() == ["update-codex"])
        #expect(!fixture.store.serversChangingAIs.contains(fixture.server.id))
    }
}

/// OpenCode on the server is not enough: without a model provider a bot cannot answer on it.
@Test @MainActor func anOpenCodeWithoutAProviderIsNotReady() async throws {
    let connected = LockedTrace()
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais":
            return (200, ["can_add_ai": true, "verified_install": true, "programs": [
                ["id": "opencode", "name": "OpenCode", "installed": true, "template": "swarmhub-opencode", "template_written": true, "how": ""] as [String: Any],
            ]] as [String: Any])
        case "/api/runtime-account/swarmhub-opencode":
            let body: [String: Any] = connected.read().isEmpty
                ? ["state": "unreported", "needs_provider": true]
                : ["state": "signed_in"]
            return (200, body)
        default: return (404, [:])
        }
    }
    let missing = try #require(await fixture.store.readServerAIs(on: fixture.server, key: nil, offer: nil).first)
    #expect(missing.state == .needsProvider && !missing.usable && !missing.canSignIn)
    #expect(WizardCopy.aiState(missing.state).contains("OpenCode"))
    connected.add("provider")
    let ready = try #require(await fixture.store.readServerAIs(on: fixture.server, key: nil, offer: nil).first)
    #expect(ready.state == .signedIn && ready.usable)
    // An older server cannot tell, and its OpenCode stays usable as it was.
    let older = HerdrAIRow.rows(programs: [program("opencode", "OpenCode", installed: true, template: "swarmhub-opencode", written: true)],
                                offer: nil, accounts: ["swarmhub-opencode": .init(state: .unreported)])
    #expect(older.first?.state == .unknown(canSignIn: false) && older.first?.usable == true)
}

/// While the server installs an AI its row says how much of the download is there.
@Test @MainActor func anInstallingRowSaysHowFarTheDownloadIs() async throws {
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais/claude/progress": return (200, ["stage": "downloading", "downloaded_bytes": 120_400_000, "total_bytes": 412_000_000] as [String: Any])
        case "/api/ais/codex/progress": return (200, [:])
        default: return (404, [:])
        }
    }
    let client = try fixture.store.herdrClient(for: fixture.server)
    let progress = try await client.serverAIInstallProgress("claude")
    #expect(WizardCopy.aiInstallProgress(progress) == "Downloading 120 of 412 MB (29%)")
    let idle = try await client.serverAIInstallProgress("codex")
    #expect(idle == .init() && WizardCopy.aiInstallProgress(idle) == WizardCopy.aiState(.working))
    // The size is not known yet, the last byte is still missing, and the download is complete.
    #expect(WizardCopy.aiInstallProgress(.init(stage: "downloading", downloadedBytes: 3_000_000)) == "Downloading… 3 MB")
    #expect(WizardCopy.aiInstallProgress(.init(stage: "downloading", downloadedBytes: 411_999_999, totalBytes: 412_000_000)).contains("99%"))
    #expect(WizardCopy.aiInstallProgress(.init(stage: "installing", downloadedBytes: 412_000_000, totalBytes: 412_000_000)) == "Checking and installing…")
}
