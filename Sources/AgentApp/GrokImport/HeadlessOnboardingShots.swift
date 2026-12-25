import AppKit
import SwiftUI

/// First-run shots of `--render-setup` (`--only onboarding`): what a new person sees from the first open to the first
/// answer on this Mac, on a server of their own and with no AI account yet, with the waiting, failure and empty states.
/// All made up and in memory: nothing connects, installs or signs in.
@MainActor enum HeadlessOnboardingShots {
    /// Each state of the window in the order a person meets it.
    static func flows(thisMac: HerdrServer) -> [(name: String, flow: SetupFlow)] {
        let server = HerdrServer(id: "box1", name: "Studio server", kind: .ssh, address: HerdrServer.loopback(port: HerdrServer.defaultPort), sshHost: "studio.example.com", sshUser: "deploy")
        let offer = HeadlessHerdrShots.offer
        var local = SetupFlow(); local.apply(.pickHerdr(.local))
        var nothing = local; nothing.apply(.herdrTest(.nothingHere(port: HerdrServer.defaultPort)))
        func setup(_ phase: HerdrLocalSetup) -> SetupFlow { var flow = nothing; flow.apply(.localSetup(phase)); return flow }
        var cloud = SetupFlow(); cloud.managedCloudSelected = true
        var cloudPicked = SetupFlow(); cloudPicked.apply(.pickManagedCloud)
        var connected = local; connected.apply(.herdrTest(.connected(server: thisMac, key: nil, offer: offer)))
        var reading = connected; reading.apply(.advance)
        func ais(_ rows: [HerdrAIRow]) -> SetupFlow { var flow = reading; flow.apply(.aiRows(rows)); return flow }
        // As a clean Mac reports them: nothing installed, one that the service cannot install.
        let fresh = [HerdrAIRow(id: "claude", name: "Claude Code", state: .notInstalled(canInstall: true, how: "")),
                     HerdrAIRow(id: "codex", name: "Codex", state: .notInstalled(canInstall: true, how: "")),
                     HerdrAIRow(id: "antigravity", name: "Antigravity CLI", state: .notInstalled(canInstall: true, how: "")),
                     HerdrAIRow(id: "opencode", name: "OpenCode", state: .notInstalled(canInstall: false, how: "Install OpenCode 2.3 or later on this computer from opencode.ai, then connect your provider in it."))]
        var signedOut = fresh
        signedOut[0].template = "starter-one"; signedOut[0].state = .signedOut(canSignIn: true)
        var ready = signedOut; ready[0].state = .signedIn
        var failed = fresh; failed[0].state = .failed("Sign-in not verified. Check the connection and try again.")
        let mainBot = { var flow = ais(ready); flow.apply(.advance); return flow }()
        var ssh = SetupFlow(); ssh.apply(.pickHerdr(.ssh))
        var typed = ssh; typed.herdr.sshDestination = "deploy@studio.example.com"
        var noService = typed; noService.apply(.herdrTest(.sshSetupAvailable(server, .sshNoService)))
        var refused = typed; refused.apply(.herdrTest(.failed(HerdrSetupProblem.sshFailed("deploy@studio.example.com: Permission denied (publickey).").line(for: server))))
        var sshReady = typed; sshReady.apply(.herdrTest(.connected(server: server, key: nil, offer: offer)))
        return [("where", SetupFlow()), ("where-cloud", cloud), ("cloud", cloudPicked),
                ("mac-offer", setup(.offer(hasCore: false))), ("mac-release", setup(.working(.checkingRelease))), ("mac-installing", setup(.working(.installing))),
                ("mac-download-failed", setup(.failedDownload("The internet connection appears to be offline."))),
                ("mac-core-stopped", coreStopped(local, thisMac: thisMac)), ("mac-connected", connected), ("mac-resume", SetupFlow(resuming: .local)),
                ("ai-reading", reading), ("ai-fresh", ais(fresh)), ("ai-signed-out", ais(signedOut)), ("ai-ready", ais(ready)), ("ai-failed", ais(failed)), ("ai-none", ais([])),
                ("bot", mainBot), ("server", ssh), ("server-install", noService), ("server-refused", refused), ("server-connected", sshReady)]
    }

    /// The service on this Mac answers but the part that runs the bots does not.
    static func coreStopped(_ local: SetupFlow, thisMac: HerdrServer) -> SetupFlow {
        var flow = local
        flow.apply(.herdrTest(.failed(HerdrSetupProblem.noCore.line(for: thisMac))))
        flow.apply(.localSetup(.failed(WizardCopy.macStopped)))
        return flow
    }

    static func render(write: (String, Data?) -> Void, png: @MainActor (AnyView, AppStore, NSSize) async -> Data?) async {
        let store = SetupPreview.makeStore(backendFactory: { _ in MockBackend() }); store.isSetupPreview = false
        for (name, flow) in flows(thisMac: store.herdrServers[0]) {
            write("onboarding-" + name, await png(AnyView(SetupView(preset: flow)), store, HeadlessSetup.size))
        }
        for name in ["where", "mac-offer", "ai-fresh", "ai-ready"] {
            guard let flow = flows(thisMac: store.herdrServers[0]).first(where: { $0.name == name })?.flow else { continue }
            write("onboarding-small-" + name, await png(AnyView(SetupView(preset: flow, presetSize: SetupView.smallest)), store, SetupView.smallest))
        }
        let window = NSSize(width: 760, height: 560)
        write("onboarding-empty", await png(AnyView(SetupEmptyState()), store, window))
        // The chat the setup ends in: empty, then with the first answer in it.
        guard let flow = flows(thisMac: store.herdrServers[0]).first(where: { $0.name == "bot" })?.flow,
              let bot = try? store.commitSetupWizard(server: flow.herdrServer, key: nil, main: flow.mainBot, more: [], offer: flow.herdrOffer, aiRows: flow.assignmentAIRows) else {
            write("onboarding-chat", nil); return
        }
        let chat = NSSize(width: 860, height: 640)
        write("onboarding-chat", await png(AnyView(ChatView(bot: bot).frame(width: chat.width, height: chat.height)), store, chat))
        bot.messages = [ChatMessage(role: .user, content: "Plan a 20-minute project kickoff."),
                        ChatMessage(role: .assistant, content: "Here is a short plan:\n\n1. Goals and scope, 5 minutes\n2. Owners and dates, 10 minutes\n3. Open decisions, 5 minutes")]
        write("onboarding-chat-answered", await png(AnyView(ChatView(bot: bot).frame(width: chat.width, height: chat.height)), store, chat))
    }
}
