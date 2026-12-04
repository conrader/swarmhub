import Foundation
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
        "swarmhub-claude": account(.signedIn), "swarmhub-codex": account(.signedOut), "my-agent": account(.unreported, signIn: nil)])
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
    flow.apply(.advance); #expect(flow.step == .ais && flow.stepIndex == 2 && !flow.aisReady)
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
            return (200, ["programs": [
                ["id": "claude", "name": "Claude", "installed": true, "template": "swarmhub-claude", "template_written": true, "how": "Install Claude Code."],
                ["id": "codex", "name": "Codex", "installed": true, "template": "swarmhub-codex", "template_written": true, "how": "Install Codex."],
                ["id": "gemini", "name": "Gemini", "installed": false, "template": "swarmhub-gemini", "template_written": false, "can_install": true, "how": "Install Gemini CLI."],
                ["id": "antigravity", "name": "Gemini", "installed": false, "template": "swarmhub-antigravity", "template_written": false, "can_install": false, "how": "Install Antigravity CLI."]]])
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
