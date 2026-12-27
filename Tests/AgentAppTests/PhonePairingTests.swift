import Foundation
import Testing
@testable import AgentApp

@Test func thePairingCodeCarriesTheAddressAndTokenAsAURL() throws {
    let token = String(repeating: "ab", count: 32)
    let link = try #require(PhonePairing.link(host: " myserver.example.ts.net:8444 ", token: token))
    #expect(link == "swarmhub://connect?v=1&address=https://myserver.example.ts.net:8444&token=\(token)")
    let parts = try #require(URLComponents(string: link))
    #expect(parts.queryItems?.first { $0.name == "address" }?.value == "https://myserver.example.ts.net:8444")
    #expect(PhonePairing.link(host: "", token: token) == nil && PhonePairing.link(host: "a.ts.net", token: "") == nil)
    #expect(PhonePairing.image(link) != nil)
}

@Test func aWorkspaceSaysWhichPhoneAddressesItAllows() throws {
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    let page = try decoder.decode(HerdrClient.Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[],"remote_hosts":["a.ts.net:8444"]}"#.utf8))
    #expect(page.remoteHosts == ["a.ts.net:8444"])
    let older = try decoder.decode(HerdrClient.Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[]}"#.utf8))
    #expect(older.remoteHosts == nil)
}

@Test func phonePairingAutoSetupSupportDependsOnServerKind() {
    let local = HerdrServer(id: "local", name: "This Mac", kind: .local, address: HerdrServer.loopback(port: 8787))
    let ssh = HerdrServer(id: "ssh", name: "VPS", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "vps.example")
    let address = HerdrServer(id: "addr", name: "Manual", kind: .address, address: "http://127.0.0.1:8787")
    #expect(PhonePairing.canAutoSetup(local))
    #expect(PhonePairing.canAutoSetup(ssh))
    #expect(!PhonePairing.canAutoSetup(address))
}

@Test func tailscaleStatusParsingCoversRunningLoggedOutMissingAndErrors() {
    #expect(HerdrRemoteSetup.parseTailscaleStatus("SWARMHUB_TAILSCALE_NOT_INSTALLED\n") == .notInstalled)
    #expect(
        HerdrRemoteSetup.parseTailscaleStatus(#"{"BackendState":"Running","Self":{"DNSName":"MyBox.Tail1234.ts.net."}}"#)
            == .ready(dnsName: "mybox.tail1234.ts.net")
    )
    #expect(
        HerdrRemoteSetup.parseTailscaleStatus(#"{"BackendState":"NeedsLogin","Self":{"DNSName":""}}"#)
            == .needsLogin
    )
    #expect(
        HerdrRemoteSetup.parseTailscaleStatus(#"{"BackendState":"Stopped","Self":{"DNSName":"box.ts.net."}}"#)
            == .notRunning
    )
    #expect(
        HerdrRemoteSetup.parseTailscaleStatus(#"{"BackendState":"Running","Self":{"DNSName":""}}"#)
            == .missingDNSName
    )
    #expect(
        HerdrRemoteSetup.parseTailscaleStatus("failed to connect to local tailscaled; is tailscaled running?")
            == .notRunning
    )
    #expect(
        HerdrRemoteSetup.parseTailscaleStatus("Logged out.")
            == .needsLogin
    )
    if case .failed = HerdrRemoteSetup.parseTailscaleStatus(#"{"BackendState":"Running","Self":{"DNSName":"bad host; rm -rf /"}}"#) {
        // Expected rejection of unsafe DNSName.
    } else {
        Issue.record("Expected unsafe Tailscale DNS name to be rejected.")
    }
}

@Test func tailscaleServeAndPersistScriptsValidateInputsAndDiagnoseOutput() {
    #expect(HerdrRemoteSetup.isSafeTailscaleHost("my-box.tail123.ts.net"))
    #expect(!HerdrRemoteSetup.isSafeTailscaleHost(""))
    #expect(!HerdrRemoteSetup.isSafeTailscaleHost("nodot"))
    #expect(!HerdrRemoteSetup.isSafeTailscaleHost("-bad.ts.net"))
    #expect(!HerdrRemoteSetup.isSafeTailscaleHost("bad;cmd.ts.net"))

    #expect(HerdrRemoteSetup.isSafeRemoteHost("my-box.tail123.ts.net:8444"))
    #expect(HerdrRemoteSetup.isSafeRemoteHost("my-box.tail123.ts.net"))
    #expect(!HerdrRemoteSetup.isSafeRemoteHost("my-box.tail123.ts.net:99999"))
    #expect(!HerdrRemoteSetup.isSafeRemoteHost("my-box.tail123.ts.net:8444,other.ts.net"))

    #expect(HerdrRemoteSetup.isSafeLaunchdLabel("com.konrad.agentapp.service"))
    #expect(!HerdrRemoteSetup.isSafeLaunchdLabel("../bad"))
    #expect(!HerdrRemoteSetup.isSafeLaunchdLabel("bad label"))

    #expect(HerdrRemoteSetup.tailscaleServeScript(port: 0) == nil)
    #expect(HerdrRemoteSetup.tailscaleServeScript(port: 70000) == nil)
    let serveScript = HerdrRemoteSetup.tailscaleServeScript(port: 8787)
    #expect(serveScript?.contains("serve --bg --https=8444") == true)
    #expect(serveScript?.contains("http://127.0.0.1:8787") == true)
    #expect(serveScript?.contains("/Applications/Tailscale.app/Contents/MacOS/Tailscale") == true)

    #expect(HerdrRemoteSetup.tailscaleServeProblem(in: "SWARMHUB_TAILSCALE_SERVE_OK\n", serverName: "VPS") == nil)
    #expect(HerdrRemoteSetup.tailscaleServeProblem(in: "SWARMHUB_TAILSCALE_NOT_INSTALLED\n", serverName: "VPS")?.contains("not installed") == true)
    let notEnabled = HerdrRemoteSetup.tailscaleServeProblem(
        in: "SWARMHUB_TAILSCALE_SERVE_NOT_ENABLED\nServe is not enabled on your tailnet. To enable, visit: https://login.tailscale.com/f/serve?node=abc\n",
        serverName: "VPS"
    )
    #expect(notEnabled?.contains("https://login.tailscale.com/f/serve?node=abc") == true)
    let permDenied = HerdrRemoteSetup.tailscaleServeProblem(in: "SWARMHUB_TAILSCALE_SERVE_PERMISSION_DENIED\nAccess denied\n", serverName: "VPS")
    #expect(permDenied?.contains("tailscale set --operator=$USER") == true)

    #expect(HerdrRemoteSetup.persistRemoteHostScript(remoteHost: "bad host", port: 8787) == nil)
    #expect(HerdrRemoteSetup.persistRemoteHostScript(remoteHost: "box.ts.net:8444", port: 0) == nil)
    #expect(HerdrRemoteSetup.persistRemoteHostScript(remoteHost: "box.ts.net:8444", port: 8787, launchdLabel: "../evil") == nil)
    let persistScript = HerdrRemoteSetup.persistRemoteHostScript(remoteHost: "box.ts.net:8444", port: 8787)
    #expect(persistScript?.contains("20-swarmhub-remote-hosts.conf") == true)
    #expect(persistScript?.contains("/usr/libexec/PlistBuddy") == true)
    #expect(persistScript?.contains("launchctl bootstrap") == true)

    #expect(HerdrRemoteSetup.persistRemoteHostProblem(in: "SWARMHUB_REMOTE_HOST_PERSISTED\n", remoteHost: "box.ts.net:8444", serverName: "VPS") == nil)
    #expect(HerdrRemoteSetup.persistRemoteHostProblem(in: "SWARMHUB_SERVICE_NO_SESSION\n", remoteHost: "box.ts.net:8444", serverName: "Mac")?.contains("desktop session") == true)
    #expect(HerdrRemoteSetup.persistRemoteHostProblem(in: "SWARMHUB_SERVICE_MANUAL_RESTART\n", remoteHost: "box.ts.net:8444", serverName: "VPS")?.contains("SWARMHUB_REMOTE_HOSTS=box.ts.net:8444") == true)
    #expect(HerdrRemoteSetup.persistRemoteHostProblem(in: "SWARMHUB_SERVICE_RESTART_TIMEOUT\n", remoteHost: "box.ts.net:8444", serverName: "VPS")?.contains("did not answer in time") == true)
}

@Test @MainActor func phonePairingModelTransitionsFromEmptyThroughSetupToQRCode() async {
    let model = PhonePairingModel()
    var configured = false
    var observedSteps: [String] = []
    model.loadWorkspace = {
        HerdrClient.Workspace(
            core: "c", version: nil, agents: [], templates: [],
            remoteHosts: configured ? ["vps.tail123.ts.net:8444"] : []
        )
    }
    model.enableAccess = { progress in
        progress("Checking Tailscale on VPS…")
        observedSteps.append(model.setupProgress ?? "")
        progress("Configuring Tailscale Serve on VPS…")
        observedSteps.append(model.setupProgress ?? "")
        configured = true
        return "vps.tail123.ts.net:8444"
    }

    await model.load()
    #expect(model.hosts == [])
    #expect(model.selectedHost == "")
    #expect(model.loadProblem == nil && !model.shown)

    await model.enable()
    #expect(observedSteps == ["Checking Tailscale on VPS…", "Configuring Tailscale Serve on VPS…"])
    #expect(!model.settingUp && model.setupProgress == nil)
    #expect(model.setupProblem == nil)
    #expect(model.hosts == ["vps.tail123.ts.net:8444"])
    #expect(model.selectedHost == "vps.tail123.ts.net:8444")
    #expect(!model.shown)
    #expect(model.setupNote?.contains("https://vps.tail123.ts.net:8444") == true)
}

@Test @MainActor func phonePairingModelHandlesSetupFailureAndRetry() async {
    let model = PhonePairingModel()
    var shouldFail = true
    var hosts: [String] = []
    model.loadWorkspace = {
        HerdrClient.Workspace(core: "c", version: nil, agents: [], templates: [], remoteHosts: hosts)
    }
    model.enableAccess = { _ in
        if shouldFail {
            throw BackendError.unavailable("Tailscale is not signed in on VPS.")
        }
        hosts = ["vps.tail123.ts.net:8444"]
        return "vps.tail123.ts.net:8444"
    }

    await model.load()
    #expect(model.hosts == [])

    await model.enable()
    #expect(!model.settingUp && model.setupProgress == nil)
    #expect(model.hosts == [])
    #expect(!model.shown)
    #expect(model.setupProblem == "Tailscale is not signed in on VPS.")

    shouldFail = false
    await model.enable()
    #expect(model.setupProblem == nil)
    #expect(model.hosts == ["vps.tail123.ts.net:8444"])
    #expect(model.selectedHost == "vps.tail123.ts.net:8444")
    #expect(!model.shown)
}

@Test @MainActor func phonePairingModelReportsWhenServerStillOmitsHostAfterSetup() async {
    let model = PhonePairingModel()
    model.loadWorkspace = {
        HerdrClient.Workspace(core: "c", version: nil, agents: [], templates: [], remoteHosts: [])
    }
    model.enableAccess = { _ in "vps.tail123.ts.net:8444" }

    await model.load()
    await model.enable()
    #expect(model.hosts == [])
    #expect(!model.shown)
    #expect(model.setupProblem?.contains("did not report it yet") == true)

    model.reset()
    #expect(model.hosts == nil && model.selectedHost.isEmpty && model.setupProblem == nil && !model.showManualInstructions)
}

@Test @MainActor func herdrClientAddRemoteHostPostsHostAndDecodesRemoteHosts() async throws {
    let mock = MockHTTPProtocol.serve { request in
        #expect(request.httpMethod == "POST")
        #expect(request.url?.path == "/api/remote-hosts")
        return (200, ["remote_hosts": ["box.tail123.ts.net:8444"]])
    }
    var client = HerdrClient(baseURL: URL(string: "http://" + mock.host)!, token: String(repeating: "ab", count: 32))
    client.session = mock.session
    let hosts = try await client.addRemoteHost("box.tail123.ts.net:8444")
    #expect(hosts == ["box.tail123.ts.net:8444"])
}

@Test func tailscaleChecklistNamesTheServerAndLinksEveryStep() {
    let local = HerdrServer(id: "local", name: "This Mac", kind: .local, address: HerdrServer.loopback(port: 8787))
    let ssh = HerdrServer(id: "ssh", name: "VPS", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "vps.example")
    let steps = TailscaleGuide.steps(for: ssh)
    #expect(steps.map(\.id) == [1, 2, 3])
    #expect(steps[0].text.contains("VPS"))
    #expect(TailscaleGuide.steps(for: local)[0].text != steps[0].text)
    #expect(steps.map(\.url) == [TailscaleGuide.download, TailscaleGuide.iPhone, TailscaleGuide.admin])
    for step in steps {
        #expect(step.url.scheme == "https" && ExternalLink.canOpenURL(step.url))
        #expect(step.url.host == "tailscale.com" || step.url.host == "login.tailscale.com")
        #expect(!step.text.isEmpty && !step.button.isEmpty)
    }
}

@Test func tailscaleHelpIsTranslatedInEveryLocale() {
    let keys = [
        "What you need first", "Install Tailscale on this Mac and sign in.", "Install Tailscale on %@ and sign in.",
        "Install Tailscale on your iPhone and sign in to the same account.",
        "Turn on MagicDNS and HTTPS certificates in the Tailscale admin console.",
        "Download Tailscale", "Get it for iPhone", "Open admin console",
        "Your iPhone needs the Tailscale app, signed in to the same account.", "Not on Tailscale yet?",
    ]
    for key in keys {
        #expect(L10n.tr(key, locale: "en") == key)
        for locale in L10n.supportedLocales where locale != "en" {
            #expect(L10n.tr(key, locale: locale) != key, "'\(key)' is not translated in \(locale)")
        }
    }
    #expect(L10n.tr("Install Tailscale on %@ and sign in.", "VPS", locale: "pl") == "Zainstaluj Tailscale na VPS i zaloguj się.")
}

/// No App Store or public TestFlight link exists yet, so the card sends a person to steps that must be there.
@Test func thePhoneAppGuideLinksToInstallStepsThatExist() throws {
    for url in [PhoneAppGuide.install, PhoneAppGuide.ntfy] {
        #expect(url.scheme == "https" && ExternalLink.canOpenURL(url))
    }
    let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    let path = try #require(PhoneAppGuide.install.path.components(separatedBy: "/blob/main/").last)
    let anchor = try #require(PhoneAppGuide.install.fragment)
    let page = try String(contentsOf: repoRoot.appending(path: path), encoding: .utf8)
    let anchors = page.split(separator: "\n").filter { $0.hasPrefix("## ") }
        .map { $0.dropFirst(3).lowercased().replacingOccurrences(of: " ", with: "-") }
    #expect(anchors.contains(anchor))
    let readme = try String(contentsOf: repoRoot.appending(path: "README.md"), encoding: .utf8)
    #expect(readme.contains("(\(path)#\(anchor))"), "README.md does not link to the same steps")
}

@Test func thePhoneAppGuideIsTranslatedInEveryLocale() {
    let install = "Install %@ for iPhone first. It isn’t on the App Store or TestFlight yet, so you build it yourself with Xcode on a Mac."
    let alerts = "Without Xcode, your iPhone can still get alerts: enter an ntfy topic address under “%@” and subscribe to the topic in the ntfy app."
    let card = "Alerts when SwarmHub is closed"
    for key in [install, "How to install it", alerts, "Get ntfy", "This address is for the app. It doesn’t open in Safari.", card] {
        #expect(L10n.tr(key, locale: "en") == key)
        for locale in L10n.supportedLocales where locale != "en" {
            #expect(L10n.tr(key, locale: locale) != key, "'\(key)' is not translated in \(locale)")
        }
    }
    for locale in L10n.supportedLocales {
        let note = L10n.tr(install, "SwarmHub", locale: locale)
        #expect(note.contains("SwarmHub") && note.contains("App Store") && note.contains("TestFlight") && note.contains("Xcode"), "\(locale): \(note)")
        let title = L10n.tr(card, locale: locale)
        #expect(L10n.tr(alerts, title, locale: locale).contains(title), "\(locale) does not name the alerts card")
    }
}
