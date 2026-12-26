import Foundation
import Testing
@testable import AgentApp

// The server's Browser Box switch (`GET`/`POST /api/browser-box`): Settings → Servers and the Desktop tab's Off state
// turn it on and off without a terminal on the server.

private let route = "/api/browser-box"
private let image = "ghcr.io/conrader/swarmhub-browser@sha256:b8be"

private func client(_ handler: @escaping MockHTTPProtocol.Handler) -> (HerdrClient, String) {
    let (host, session) = MockHTTPProtocol.serve(handler)
    return (HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "secret-token", session: session), host)
}

private func json(_ request: URLRequest) -> [String: Any] {
    (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]) ?? [:]
}

/// The status as `swarmhub-herdr service browser status` prints it on a server with rootful Docker (DMT, 0.2.60).
private func rootfulDocker(enabled: Bool = false) -> [String: Any] {
    ["enabled": enabled, "image": image, "install": NSNull(), "isolates": true, "rootless": false, "runtime": "docker",
     "daemon": "approved-daemon", "docker_target": "work (unix:///work.sock)"]
}
private func rootlessDocker(enabled: Bool = false) -> [String: Any] {
    ["enabled": enabled, "image": image, "install": NSNull(), "isolates": true, "rootless": true, "runtime": "docker"]
}
private func noRuntime() -> [String: Any] { [
    "enabled": false, "image": image, "install": "Install Docker in rootless mode (Podman is not supported yet), then run this again.",
    "isolates": "No container runtime is installed.", "rootless": NSNull(), "runtime": NSNull(),
] }

private func posts(_ host: String) -> [URLRequest] { MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" } }

@MainActor private func model(_ c: HerdrClient) -> BrowserBoxSwitch {
    let model = BrowserBoxSwitch()
    model.client = { c }
    return model
}

// MARK: Status

@Test func serverStatusDecodesRuntimeAndRootful() async throws {
    let (c, host) = client { request -> (Int, Any) in request.url?.path == route ? (200, rootfulDocker()) : (404, Data()) }
    let status = try #require(try await c.browserBoxServer())
    #expect(!status.enabled && status.runtime == "docker" && status.rootless == false && status.rootful)
    #expect(status.isolationProblem == nil && status.install == nil && status.canTurnOn)
    #expect(status.runtimeLabel == "Docker (runs as root)")
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(sent.httpMethod == "GET" && sent.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")
}

@Test func serverStatusWithoutARuntimeCarriesTheInstallHint() async throws {
    let (c, _) = client { _ in (200, noRuntime()) }
    let status = try #require(try await c.browserBoxServer())
    #expect(status.runtime == nil && status.rootless == nil && !status.rootful && !status.canTurnOn)
    #expect(status.runtimeLabel == nil)
    #expect(status.isolationProblem == "No container runtime is installed.")
    // The server's sentence is for its command line; the app says it in its own words.
    #expect(status.installAdvice == "Install Docker in rootless mode (Podman is not supported yet), then turn the Browser Box on here.")
}

@Test func runtimeNames() throws {
    func label(_ runtime: String, rootless: Any) throws -> String? {
        let body = try JSONSerialization.data(withJSONObject: ["enabled": false, "runtime": runtime, "rootless": rootless, "isolates": true, "install": NSNull()])
        return try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self, from: body).runtimeLabel
    }
    #expect(try label("docker", rootless: true) == "Docker")
    #expect(try label("docker", rootless: NSNull()) == "Docker")
    #expect(try label("podman", rootless: false) == "Podman (runs as root)")
    #expect(try label("apple-container", rootless: true) == "Apple container")
    #expect(try label("something-new", rootless: true) == "something-new")
}

@Test func anIsolationRefusalBlocksTurningOn() throws {
    let body = try JSONSerialization.data(withJSONObject: ["enabled": false, "runtime": "podman", "rootless": true,
                                                           "isolates": "Podman's isolation is not verified yet; use Docker (rootless preferred).", "install": NSNull()])
    let status = try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self, from: body)
    #expect(!status.canTurnOn && status.isolationProblem?.hasPrefix("Podman's isolation") == true)
}

@Test func anOlderServerHidesTheSwitch() async throws {
    let (c, _) = client { _ -> (Int, Any) in (404, Data()) }
    #expect(try await c.browserBoxServer() == nil)
    let switcher = await model(c)
    await switcher.load()
    await MainActor.run {
        #expect(switcher.hidden && switcher.status == nil && switcher.problem == nil)
        #expect(BrowserBoxSwitch.olderServer == "Update this server to use Browser Box.")
    }
}

@Test func whoHasTheBrowserAsksOnlyTheCheapRouteAndAnOlderServerMeansEveryBot() async throws {
    // This server: only `/api/browser-box/bot`, never the status that probes the container runtime.
    let (now, _) = client { request -> (Int, Any) in
        request.url?.path == "/api/browser-box/bot" ? (200, ["bot": "ana"]) : (500, ["error": "probed"])
    }
    #expect(try await now.browserBoxHolder() == .bot("ana"))
    let (nobody, _) = client { _ -> (Int, Any) in (200, ["bot": NSNull()]) }
    #expect(try await nobody.browserBoxHolder() == .bot(nil))
    // A server without the cheap route: its status, without `bot`, means every bot has a box.
    let (older, _) = client { request -> (Int, Any) in
        request.url?.path == "/api/browser-box" ? (200, rootlessDocker()) : (404, Data())
    }
    #expect(try await older.browserBoxHolder() == .everyBot)
    let (oldest, _) = client { _ -> (Int, Any) in (404, Data()) }
    #expect(try await oldest.browserBoxHolder() == .everyBot)
    let status = try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self,
                                          from: JSONSerialization.data(withJSONObject: rootlessDocker().merging(["bot": NSNull()]) { $1 }))
    #expect(status.holder == .bot(nil))
}

// MARK: Turning it on and off

@Test @MainActor func rootfulDockerAsksFirstAndSendsAllowRootfulOnlyAfterConfirming() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" { return (200, rootfulDocker(enabled: true)) }
        return (200, rootfulDocker())
    }
    let switcher = model(c)
    await switcher.load()
    await switcher.turn(on: true)
    #expect(switcher.confirmingRootful)
    #expect(posts(host).isEmpty)
    #expect(switcher.rootfulMessage.contains("work (unix:///work.sock)"))

    // Cancelling sends nothing.
    switcher.cancelRootful()
    #expect(!switcher.confirmingRootful && posts(host).isEmpty && switcher.status?.enabled == false)

    await switcher.turn(on: true)
    await switcher.confirmRootful()
    let sent = try #require(posts(host).first)
    #expect(posts(host).count == 1)
    #expect(json(sent)["enabled"] as? Bool == true && json(sent)["allow_rootful"] as? Bool == true)
    #expect(json(sent)["daemon"] as? String == "approved-daemon")
    #expect(sent.timeoutInterval >= 400)
    #expect(switcher.status?.enabled == true && switcher.problem == nil && !switcher.confirmingRootful)
    #expect(switcher.note == BrowserBoxSwitch.turnedOn)
    #expect(BrowserBoxSwitch.rootfulQuestion == "Docker on this server runs as root. The box is still isolated: its Chrome can’t reach this server or your network. Turn on?")
}

@Test @MainActor func rootlessDockerTurnsOnWithoutAsking() async throws {
    let (c, host) = client { request -> (Int, Any) in (200, request.httpMethod == "POST" ? rootlessDocker(enabled: true) : rootlessDocker()) }
    let switcher = model(c)
    await switcher.turn(on: true) // loads the status itself first, as the Desktop tab does
    #expect(!switcher.confirmingRootful)
    let sent = try #require(posts(host).first)
    #expect(json(sent)["enabled"] as? Bool == true && json(sent)["allow_rootful"] as? Bool == false)
    #expect(switcher.status?.enabled == true)
    #expect(switcher.note == BrowserBoxSwitch.turnedOn && switcher.note?.contains("first time it is used") == true)
}

@Test @MainActor func turningOffSendsEnabledFalse() async throws {
    let (c, host) = client { request -> (Int, Any) in (200, request.httpMethod == "POST" ? rootfulDocker(enabled: false) : rootfulDocker(enabled: true)) }
    let switcher = model(c)
    await switcher.load()
    await switcher.turn(on: false)
    #expect(!switcher.confirmingRootful)
    let sent = try #require(posts(host).first)
    #expect(json(sent)["enabled"] as? Bool == false && json(sent)["allow_rootful"] as? Bool == false)
    #expect(switcher.status?.enabled == false && switcher.note == BrowserBoxSwitch.turnedOff)
}

@Test @MainActor func aRefusalShowsInlineNotAsAnAlert() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let why = "Docker's daemon did not answer. Start Docker, then run this again."
    let (c, _) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" { return (409, ["error": why]) }
        return (200, rootlessDocker())
    }
    let switcher = model(c)
    await switcher.load()
    await switcher.turn(on: true)
    #expect(switcher.problem == "Docker's daemon did not answer. Start Docker, then turn the Browser Box on here.")
    #expect(switcher.status?.enabled == false && switcher.note == nil && !switcher.busy)
    #expect(store.modalErrorMessage == nil)
}

/// A server that found rootful Docker only while turning on (the status said otherwise) refuses with its command-line
/// advice; the app asks the same question instead of showing a flag to type.
@Test @MainActor func aRootfulRefusalBecomesTheQuestion() async throws {
    let refusal = "This server's Docker runs as root, so turning on the browser box gives SwarmHub's account root-equivalent access to this server.\nRun this again with --allow-rootful to turn it on."
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" {
            if json(request)["allow_rootful"] as? Bool == true { return (200, rootfulDocker(enabled: true)) }
            return (409, ["error": refusal])
        }
        let attempts = MockHTTPProtocol.recorded(request.url?.host ?? "").filter { $0.httpMethod == "POST" }
        return (200, attempts.isEmpty ? rootlessDocker() : rootfulDocker())
    }
    let switcher = model(c)
    await switcher.turn(on: true)
    #expect(switcher.confirmingRootful && switcher.problem == nil)
    await switcher.confirmRootful()
    #expect(posts(host).count == 2 && switcher.status?.enabled == true)
}

@Test @MainActor func turningOnAnOlderServerSaysToUpdate() async throws {
    let (c, host) = client { _ -> (Int, Any) in (404, Data()) }
    let switcher = model(c)
    await switcher.turn(on: true)
    #expect(switcher.hidden && switcher.problem == BrowserBoxSwitch.olderServer && posts(host).isEmpty)
}

@Test @MainActor func dockerDiagnosticsDistinguishPermissionDeniedStoppedAndPrepFlow() async throws {
    @Sendable func permPayload(enabled: Bool = false) -> [String: Any] { [
        "enabled": enabled, "image": image, "install": NSNull(),
        "isolates": "Docker is installed, but the workspace user (swarmhub) does not have permission to access the Docker socket (unix:///var/run/docker.sock).",
        "rootless": NSNull(), "runtime": "docker",
        "diagnosis": "permission_denied", "user": "swarmhub",
        "socket": "/var/run/docker.sock",
        "prep_command": "sudo usermod -aG docker swarmhub",
    ] }
    @Sendable func stoppedPayload() -> [String: Any] { [
        "enabled": false, "image": image, "install": NSNull(),
        "isolates": "Docker is installed, but the Docker daemon is not running.",
        "rootless": NSNull(), "runtime": "docker",
        "diagnosis": "daemon_not_running",
        "prep_command": "sudo systemctl enable --now docker",
    ] }
    let permStatus = try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self,
                                              from: JSONSerialization.data(withJSONObject: permPayload()))
    #expect(permStatus.diagnosis == .permissionDenied && permStatus.user == "swarmhub")
    #expect(permStatus.socket == "/var/run/docker.sock")
    #expect(permStatus.prepCommand == "sudo usermod -aG docker swarmhub" && !permStatus.canTurnOn)
    #expect(BrowserBoxSwitch.showsDiagnostics(for: permStatus))

    let enabledButDenied = try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self,
                                                    from: JSONSerialization.data(withJSONObject: permPayload(enabled: true)))
    #expect(BrowserBoxSwitch.showsDiagnostics(for: enabledButDenied), "diagnostics stay visible if Docker breaks while enabled")

    var enabledRootful = rootfulDocker()
    enabledRootful["enabled"] = true
    enabledRootful["diagnosis"] = "rootful_consent_required"
    let enabledNeedsRenewal = try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self,
                                                       from: JSONSerialization.data(withJSONObject: enabledRootful))
    #expect(BrowserBoxSwitch.showsDiagnostics(for: enabledNeedsRenewal), "diagnostics stay visible when rootful consent must be renewed")

    let stoppedStatus = try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self,
                                                 from: JSONSerialization.data(withJSONObject: stoppedPayload()))
    #expect(stoppedStatus.diagnosis == .daemonNotRunning && !stoppedStatus.canTurnOn)
    #expect(!BrowserBoxSwitch.prepRequiresConsent(.daemonNotRunning))
    #expect(BrowserBoxSwitch.prepRequiresConsent(.permissionDenied))
    #expect(BrowserBoxSwitch.prepRequiresConsent(.notInstalled))
    #expect(HerdrRemoteSetup.dockerPrepScript(for: .permissionDenied, socketPath: nil, workspaceUser: "swarmhub") == nil)
    #expect(HerdrRemoteSetup.dockerPrepScript(for: .permissionDenied, socketPath: "/var/run/docker.sock", workspaceUser: nil) == nil)
    let permScript = HerdrRemoteSetup.dockerPrepScript(for: .permissionDenied, socketPath: "/var/run/docker.sock", workspaceUser: "swarmhub")
    #expect(permScript != nil)
    #expect(permScript?.contains(#"[ "$(id -un)" != "$target" ]"#) == true)
    #expect(permScript?.contains("SWARMHUB_DOCKER_USER_MISMATCH") == true)
    #expect(permScript?.contains("loginctl terminate-user") == false)
    let startScript = HerdrRemoteSetup.dockerPrepScript(for: .daemonNotRunning, socketPath: "/var/run/docker.sock", workspaceUser: "swarmhub")
    #expect(startScript?.contains("sudo -n systemctl enable --now docker\n") == true)
    #expect(startScript?.contains(#"sudo -n DOCKER_HOST="unix://$sock" docker info"#) == true)

    #expect(HerdrRemoteSetup.manualDockerPrepCommand(for: .permissionDenied, socketPath: "/var/run/docker.sock", workspaceUser: "swarmhub") == "[ ! -L /var/run/docker.sock ] && [ -S /var/run/docker.sock ] && sudo usermod -aG docker swarmhub && sudo setfacl -m u:swarmhub:rw /var/run/docker.sock")
    #expect(HerdrRemoteSetup.manualDockerPrepCommand(for: .permissionDenied, socketPath: "/tmp/evil.sock", workspaceUser: "swarmhub") == nil)
    #expect(HerdrRemoteSetup.manualDockerPrepCommand(for: .notInstalled, socketPath: nil, workspaceUser: "swarmhub", serverKind: .local) == nil)
    let installScript = HerdrRemoteSetup.dockerPrepScript(for: .notInstalled, socketPath: nil, workspaceUser: "swarmhub")
    #expect(installScript?.contains("get.docker.com") == false && installScript?.contains("if ! command -v docker") == true && installScript?.contains("apt-get install -y docker.io") == true)

    let calls = LockedTrace()
    let (c, _) = client { _ -> (Int, Any) in
        calls.add("status")
        // Call 1: initial load, Call 2: refreshStatus, Call 3: fresh recheck inside runPrep, Call 4: post-prep load.
        return calls.read().count >= 4 ? (200, rootfulDocker()) : (200, permPayload())
    }
    let switcher = model(c)
    var prepRuns = 0
    switcher.prepareDocker = { status in
        prepRuns += 1
        #expect(status.diagnosis == .permissionDenied && status.socket == "/var/run/docker.sock")
        return "Docker preparation completed."
    }
    await switcher.load()
    #expect(switcher.status?.diagnosis == .permissionDenied)
    await switcher.refreshStatus()
    #expect(switcher.note == "Docker socket access is still denied for the workspace user.")
    await switcher.requestPrep()
    #expect(switcher.confirmingPrep == .init(diagnosis: .permissionDenied, socket: "/var/run/docker.sock", user: "swarmhub") && prepRuns == 0)
    await switcher.confirmPrep()
    #expect(prepRuns == 1 && switcher.confirmingPrep == nil)
    #expect(switcher.status?.diagnosis == .rootfulConsentRequired)
    #expect(switcher.status?.canTurnOn == true && switcher.problem == nil)
    #expect(switcher.note?.contains("Docker preparation completed.") == true)

    // When a start attempt throws (e.g. SSH login lacks socket permission) but the workspace status changed,
    // runPrep still refreshes the live workspace status.
    let startCalls = LockedTrace()
    let (startClient, _) = client { _ -> (Int, Any) in
        startCalls.add("status")
        // Call 1: initial load, Call 2: fresh recheck before prep, Call 3: post-error load.
        return startCalls.read().count <= 2 ? (200, stoppedPayload()) : (200, permPayload())
    }
    let startSwitcher = model(startClient)
    startSwitcher.prepareDocker = { _ in throw BackendError.unavailable("Docker still did not answer.") }
    await startSwitcher.load()
    #expect(startSwitcher.status?.diagnosis == .daemonNotRunning)
    await startSwitcher.requestPrep()
    #expect(startSwitcher.status?.diagnosis == .permissionDenied)
    #expect(startSwitcher.problem?.contains("still did not answer") == true)
}

// MARK: The server sets up what the box needs (`can_install`, `POST /api/browser-box/install`)

private let installRoute = "/api/browser-box/install"

/// A Mac with nothing to run the box on, whose server can set it up by itself.
private func bareMac(job: Any = NSNull(), bytes: Any = 480_000_000) -> [String: Any] {
    noRuntime().merging(["diagnosis": "not_installed", "can_install": true, "install_bytes": bytes, "install_job": job]) { $1 }
}
private func job(_ state: String, _ step: String, done: Any = 0, total: Any = 480_000_000, error: Any = NSNull()) -> [String: Any] {
    ["state": state, "step": step, "done_bytes": done, "total_bytes": total, "error": error]
}
/// The same Mac once the server is done.
private func setUpMac(enabled: Bool = true) -> [String: Any] {
    rootlessDocker(enabled: enabled).merging(["can_install": false, "install_bytes": NSNull(), "install_job": job("done", "enable")]) { $1 }
}
private func decoded(_ fields: [String: Any]) throws -> HerdrClient.BrowserBoxServer {
    try JSONDecoder().decode(HerdrClient.BrowserBoxServer.self, from: JSONSerialization.data(withJSONObject: fields))
}

/// A server whose answers the test moves on: what `GET` says now, and what `POST …/install` answers (and leaves behind).
private final class SetupServer: @unchecked Sendable {
    private let lock = NSLock()
    private var now: (Int, Any)
    private var answer: (status: Int, body: Any, after: [String: Any]?)
    init(_ status: [String: Any], install: (status: Int, body: Any, after: [String: Any]?) = (500, Data(), nil)) {
        now = (200, status); answer = install
    }
    func set(_ status: [String: Any]) { lock.withLock { now = (200, status) } }
    func fail(_ code: Int) { lock.withLock { now = (code, ["error": "The workspace is restarting."]) } }
    func onInstall(_ status: Int, _ body: Any, after: [String: Any]? = nil) { lock.withLock { answer = (status, body, after) } }
    func handle(_ request: URLRequest) -> (Int, Any) {
        lock.withLock {
            guard request.httpMethod == "POST" else { return now }
            guard request.url?.path == installRoute else { return (500, ["error": "unexpected"]) }
            if let after = answer.after { now = (200, after) }
            return (answer.status, answer.body)
        }
    }
}

@MainActor private func setupModel(_ server: SetupServer) -> (BrowserBoxSwitch, String) {
    let (c, host) = client { server.handle($0) }
    let switcher = model(c)
    switcher.installPause = .milliseconds(5)
    return (switcher, host)
}

@Test func anOlderServersStatusHasNoSetup() throws {
    let status = try decoded(noRuntime())
    #expect(!status.canInstall && status.installBytes == nil && status.installJob == nil && !status.installsItself)
    #expect(BrowserBoxSwitch.showsDiagnostics(for: status), "the advice for the person stays as it was")
    #expect(try decoded(rootfulDocker()).installJob == nil)
}

@Test func theSetupFieldsDecode() throws {
    let idle = try decoded(bareMac())
    #expect(idle.canInstall && idle.installsItself && idle.installBytes == 480_000_000 && idle.installJob == nil)
    #expect(!BrowserBoxSwitch.showsDiagnostics(for: idle), "nothing for the person to install")
    #expect(try decoded(bareMac(bytes: NSNull())).installBytes == nil)

    let running = try decoded(bareMac(job: job("running", "download", done: 120_000_000)))
    let download = try #require(running.installJob)
    #expect(download.state == .running && download.step == .download && download.error == nil)
    #expect(download.doneBytes == 120_000_000 && download.totalBytes == 480_000_000 && download.fraction == 0.25)
    #expect(!BrowserBoxSwitch.showsDiagnostics(for: running))

    let failed = try #require(try decoded(bareMac(job: job("failed", "unpack", error: "The disk is full."))).installJob)
    #expect(failed.state == .failed && failed.step == .unpack && failed.error == "The disk is full.")
    #expect(try decoded(setUpMac()).installJob?.state == .done)

    // What is there and works is used as it is.
    #expect(try !decoded(rootlessDocker().merging(["can_install": true]) { $1 }).installsItself)
}

@Test func wordsOfANewerServerDoNotBreakTheStatus() throws {
    let newer = try decoded(bareMac(job: job("paused", "verify", done: 1.5, total: NSNull())))
    #expect(newer.installsItself && newer.installJob?.state == .unknown && newer.installJob?.step == .unknown)
    #expect(newer.installJob?.doneBytes == 1 && newer.installJob?.totalBytes == nil && newer.installJob?.fraction == nil)
    #expect(BrowserBoxSwitch.installProgress(newer.installJob) == "Setting up…")
    // Another shape altogether: the rest of the status is still read.
    let odd = try decoded(bareMac(job: "soon", bytes: "many").merging(["can_install": "yes"]) { $1 })
    #expect(odd.installJob == nil && odd.installBytes == nil && !odd.canInstall && !odd.enabled)
    let bare = try decoded(bareMac(job: ["state": "running"]))
    #expect(bare.installJob?.state == .running && bare.installJob?.step == .unknown && bare.installJob?.error == nil)
}

@Test @MainActor func theWordsOfTheSetup() throws {
    let text = BrowserBoxSwitch.installMessage(bytes: 480_000_000, place: "this computer")
    #expect(text == "SwarmHub will download and set up what the browser needs on this computer. The download is about \(BrowserBoxSwitch.size(480_000_000)). No administrator password is needed, and other programs are not changed.")
    #expect(BrowserBoxSwitch.installMessage(bytes: nil, place: "Studio") == "SwarmHub will download and set up what the browser needs on Studio. No administrator password is needed, and other programs are not changed.")
    #expect(BrowserBoxSwitch.installConfirm == "Install and turn on")

    func words(_ step: String, done: Any = 480_000_000) throws -> String {
        BrowserBoxSwitch.installProgress(try decoded(bareMac(job: job("running", step, done: done))).installJob)
    }
    #expect(try words("download", done: 120_000_000) == "Downloading \(BrowserBoxSwitch.size(120_000_000)) of \(BrowserBoxSwitch.size(480_000_000))")
    #expect(try words("download", done: NSNull()) == "Downloading…")
    #expect(try words("unpack") == "Unpacking…")
    #expect(try words("start") == "Starting…")
    #expect(try words("enable") == "Turning on…")
    // Every byte is there, but the step still works: no full bar that stands still.
    #expect(try decoded(bareMac(job: job("running", "unpack", done: 480_000_000))).installJob?.fraction == nil)
    #expect(try decoded(bareMac(job: job("running", "start", done: 1))).installJob?.fraction == nil)

    let shown = [text, BrowserBoxSwitch.installTitle, BrowserBoxSwitch.installFailed, BrowserBoxSwitch.installStopped,
                 BrowserBoxSwitch.installContinues, BrowserBoxSwitch.installNoAnswer, BrowserBoxSwitch.turnedOn,
                 BrowserBoxSwitch.turnOnMessage(place: "this computer"), WizardCopy.browserTitle, WizardCopy.browserIntro("Ada"), WizardCopy.browserLaterNote]
    for word in ["docker", "orbstack", "colima", "container"] {
        #expect(!shown.contains { $0.lowercased().contains(word) }, "\(word) is not a word for the person")
    }
    #expect(!HerdrRemoteSetup.macNeedsNoPrep("Studio").contains("OrbStack"))
}

@Test @MainActor func turningOnAsksOnceThenSetsUpAndEndsOn() async throws {
    let server = SetupServer(bareMac(), install: (202, bareMac(job: job("running", "download")), bareMac(job: job("running", "download", done: 240_000_000))))
    let (switcher, host) = setupModel(server)
    await switcher.load()
    await switcher.turn(on: true)
    #expect(switcher.confirmingInstall && !switcher.confirmingRootful && posts(host).isEmpty)
    #expect(switcher.installMessage.contains(BrowserBoxSwitch.size(480_000_000)))

    await switcher.confirmInstall()
    let sent = try #require(posts(host).first)
    #expect(posts(host).count == 1 && sent.url?.path == installRoute && json(sent).isEmpty)
    #expect(sent.bodyData == Data("{}".utf8))
    #expect(switcher.installing && !switcher.busy && !switcher.confirmingInstall && switcher.installFailure == nil)
    #expect(switcher.installAnnouncement == "Downloading…")

    let follow = Task { await switcher.followInstall() }
    try await waitUntil { switcher.status?.installJob?.doneBytes == 240_000_000 }
    server.set(bareMac(job: job("running", "enable")))
    try await waitUntil { switcher.installAnnouncement == "Turning on…" }
    server.set(setUpMac())
    await follow.value // ends by itself with the setup
    #expect(!switcher.installing && switcher.status?.enabled == true && switcher.installFailure == nil && switcher.problem == nil)
    #expect(switcher.note == BrowserBoxSwitch.turnedOn && switcher.installAnnouncement == BrowserBoxSwitch.turnedOn)
    #expect(posts(host).count == 1)
}

@Test @MainActor func aDoubleClickSendsOneRequest() async throws {
    let running = bareMac(job: job("running", "download"))
    let server = SetupServer(bareMac(), install: (202, MockHTTPProtocol.Delayed(after: .milliseconds(50), status: 202, body: running), running))
    let (switcher, host) = setupModel(server)
    await switcher.load()
    await switcher.turn(on: true)
    await switcher.turn(on: true)
    #expect(posts(host).isEmpty)
    async let first: Void = switcher.confirmInstall()
    async let second: Void = switcher.confirmInstall()
    _ = await (first, second)
    #expect(posts(host).count == 1 && switcher.installing)
    // While it runs neither the button nor the switch starts another.
    await switcher.confirmInstall()
    await switcher.retryInstall()
    await switcher.turn(on: true)
    #expect(posts(host).count == 1 && !switcher.confirmingInstall)
}

@Test @MainActor func cancellingTheSetupSendsNothing() async throws {
    let (switcher, host) = setupModel(SetupServer(bareMac()))
    await switcher.turn(on: true) // loads the status itself first, as the Desktop tab does
    #expect(switcher.confirmingInstall)
    switcher.cancelInstall()
    await switcher.followInstall() // nothing runs: ends at once
    #expect(!switcher.confirmingInstall && !switcher.installing && !switcher.busy)
    #expect(posts(host).isEmpty && MockHTTPProtocol.recorded(host).count == 1)
    #expect(switcher.status?.enabled == false && switcher.note == nil && switcher.problem == nil && switcher.installFailure == nil)
}

@Test @MainActor func closingStopsTheReadingAndReopeningShowsTheSetupAgain() async throws {
    let server = SetupServer(bareMac(job: job("running", "download", done: 1)))
    let (closed, host) = setupModel(server)
    await closed.load()
    let follow = Task { await closed.followInstall() }
    try await waitUntil { MockHTTPProtocol.recorded(host).count >= 3 }
    follow.cancel() // Settings closed
    await follow.value
    #expect(closed.installing && !closed.installSilent && closed.problem == nil, "closing is not a failure")
    let reads = MockHTTPProtocol.recorded(host).count
    try await Task.sleep(for: .milliseconds(60))
    #expect(MockHTTPProtocol.recorded(host).count == reads, "nothing is read while nobody looks")

    server.set(bareMac(job: job("running", "unpack")))
    let (reopened, second) = setupModel(server)
    await reopened.load()
    #expect(reopened.installing && reopened.installAnnouncement == "Unpacking…")
    server.set(setUpMac())
    await reopened.followInstall()
    #expect(reopened.status?.enabled == true && reopened.note == BrowserBoxSwitch.turnedOn)
    #expect(posts(host).isEmpty && posts(second).isEmpty)
}

@Test @MainActor func theDesktopTabOffersTheSetupWithOneClick() async throws {
    let running = bareMac(job: job("running", "start"))
    let server = SetupServer(bareMac(), install: (202, running, running))
    let (tab, host) = setupModel(server)
    #expect(!BrowserBoxTurnOn.showsSetup(tab))
    await tab.readOffer()
    #expect(tab.offersSetup && BrowserBoxTurnOn.showsSetup(tab) && posts(host).isEmpty)
    #expect(tab.setupMessage == tab.installMessage && tab.setupMessage.contains(BrowserBoxSwitch.size(480_000_000)))
    // The words are beside the button: no second question, and a second click sends nothing.
    async let first: Void = tab.setUp()
    async let second: Void = tab.setUp()
    _ = await (first, second)
    #expect(posts(host).count == 1 && tab.installing && !tab.confirmingInstall && !tab.offersSetup)

    // Opened again after it failed: the reason and "Try again".
    server.set(bareMac(job: job("failed", "start", error: "It did not start.")))
    let (again, _) = setupModel(server)
    await again.readOffer()
    #expect(!again.offersSetup && again.installFailure == "It did not start." && BrowserBoxTurnOn.showsSetup(again))
}

@Test @MainActor func theDesktopTabOfAnOlderOrSilentServerStaysAsItWas() async throws {
    let older = SetupServer(noRuntime())
    let (tab, _) = setupModel(older)
    await tab.readOffer()
    #expect(tab.status == nil && tab.problem == nil && !tab.offersSetup && !tab.offersInSetupWindow && !BrowserBoxTurnOn.showsSetup(tab))
    older.fail(500)
    await tab.readOffer()
    #expect(tab.status == nil && tab.problem == nil)
}

/// The offer after the wizard: only a server that reports about setting up, and only while its browser is off.
@Test @MainActor func theSetupWindowOffersABrowserThatIsOff() async throws {
    func offered(_ fields: [String: Any]) async -> Bool {
        let (switcher, _) = setupModel(SetupServer(fields))
        await switcher.readOffer()
        return switcher.offersInSetupWindow
    }
    @Sendable func ready(enabled: Bool = false) -> [String: Any] { rootlessDocker(enabled: enabled).merging(["can_install": false]) { $1 } }
    #expect(await offered(bareMac()))
    #expect(await offered(ready()), "nothing is missing, it is only off")
    #expect(await !offered(rootlessDocker()), "an older server")
    #expect(await !offered(setUpMac()), "it is on already")
    #expect(await !offered(noRuntime().merging(["can_install": false]) { $1 }), "nothing one click could do")

    // Nothing missing: "Set up" only turns it on.
    let (c, host) = client { request -> (Int, Any) in (200, ready(enabled: request.httpMethod == "POST")) }
    let switcher = model(c)
    await switcher.readOffer()
    #expect(switcher.setupMessage == BrowserBoxSwitch.turnOnMessage(place: "this computer"))
    await switcher.setUp()
    #expect(posts(host).map { $0.url?.path } == [route] && switcher.status?.enabled == true && !switcher.offersInSetupWindow)
}

/// The browser comes after the bots are saved: no way back, optional, and the steps before it are unchanged.
@Test func theBrowserIsOfferedAfterTheWizard() {
    var flow = SetupFlow()
    flow.apply(.pickHerdr(.local))
    #expect(flow.canGoBack && !flow.step.isOptional)
    let steps = flow.stepCount
    flow.offerBrowser()
    #expect(flow.step == .browser && flow.step.isOptional && !flow.canGoBack && !flow.isLastWizardStep && flow.stepCount == steps)
    #expect(SetupFlow.Step.coreSteps.allSatisfy { flow.progressState(for: $0) == .completed })
    flow.apply(.back)
    flow.apply(.advance)
    #expect(flow.step == .browser)
    #expect(WizardCopy.progress(flow) == "Optional · Browser" && WizardCopy.browserTitle == "Let your bots use a browser" && WizardCopy.browserLater == "Not now")
}

/// Nobody chose a browser bot: turning on goes ahead, and afterwards the server says who got it.
@Test @MainActor func noBrowserBotHasToBeChosenFirst() async throws {
    let running = bareMac(job: job("running", "enable")).merging(["bot": NSNull()]) { $1 }
    let server = SetupServer(bareMac().merging(["bot": NSNull()]) { $1 }, install: (202, running, running))
    let (switcher, host) = setupModel(server)
    await switcher.load()
    #expect(switcher.status?.holder == .bot(nil) && switcher.offersSetup)
    await switcher.setUp()
    #expect(posts(host).count == 1 && !switcher.justSetUp)
    server.set(setUpMac().merging(["bot": "main-id"]) { $1 })
    await switcher.followInstall()
    #expect(switcher.justSetUp && switcher.status?.enabled == true && switcher.status?.holder == .bot("main-id"))
}

@Test @MainActor func aFailedSetupSaysWhyAndTriesAgain() async throws {
    let running = bareMac(job: job("running", "download"))
    let server = SetupServer(bareMac(), install: (202, running, running))
    let (switcher, host) = setupModel(server)
    await switcher.turn(on: true)
    await switcher.confirmInstall()
    server.set(bareMac(job: job("failed", "download", error: "The download stopped. Check the internet connection.")))
    await switcher.followInstall()
    #expect(switcher.installFailure == "The download stopped. Check the internet connection.")
    #expect(switcher.status?.enabled == false && switcher.note == nil && switcher.problem == nil)
    #expect(switcher.installAnnouncement == "The browser could not be set up. The download stopped. Check the internet connection.")

    // One click, one request, no second question.
    server.onInstall(202, running, after: running)
    await switcher.retryInstall()
    #expect(posts(host).count == 2 && switcher.installing && switcher.installFailure == nil && !switcher.confirmingInstall)
    server.set(setUpMac())
    await switcher.followInstall()
    #expect(switcher.status?.enabled == true && switcher.installFailure == nil && switcher.note == BrowserBoxSwitch.turnedOn)
}

@Test @MainActor func aRefusedSetupKeepsTheServersWords() async throws {
    let server = SetupServer(bareMac(), install: (409, ["error": "This computer needs 6 GB of free space."], nil))
    let (switcher, host) = setupModel(server)
    await switcher.turn(on: true)
    await switcher.confirmInstall()
    #expect(switcher.installFailure == "This computer needs 6 GB of free space." && switcher.problem == nil && !switcher.busy)
    // The next setup's own reason replaces the earlier one.
    let running = bareMac(job: job("running", "download"))
    server.onInstall(202, running, after: running)
    await switcher.retryInstall()
    server.set(bareMac(job: job("failed", "unpack", error: "The file is damaged.")))
    await switcher.followInstall()
    #expect(switcher.installFailure == "The file is damaged." && posts(host).count == 2)
}

/// The answer to the request is lost, but the server began: the progress shows, not an error.
@Test @MainActor func aLostAnswerIsNotAFailureWhenTheSetupRuns() async throws {
    let running = bareMac(job: job("running", "download"))
    let (switcher, host) = setupModel(SetupServer(bareMac(), install: (200, URLError(.networkConnectionLost), running)))
    await switcher.turn(on: true)
    await switcher.confirmInstall()
    #expect(switcher.installing && switcher.installFailure == nil && switcher.problem == nil && posts(host).count == 1)
}

@Test @MainActor func aSilentServerKeepsTheProgressAndAVanishedSetupIsSaid() async throws {
    let server = SetupServer(bareMac(job: job("running", "unpack")))
    let (switcher, _) = setupModel(server)
    await switcher.load()
    server.fail(503)
    let follow = Task { await switcher.followInstall() }
    try await waitUntil { switcher.installSilent }
    #expect(switcher.installing && switcher.problem == nil && switcher.installFailure == nil)
    await switcher.load()
    #expect(switcher.installSilent && switcher.problem == nil)
    // The server is back without its job: the setup is over, and that is said.
    server.set(bareMac())
    await follow.value
    #expect(!switcher.installing && !switcher.installSilent && switcher.installFailure == BrowserBoxSwitch.installStopped)
}

/// Only turning on was left: "Try again" uses the switch, and what the switch says replaces the old failure.
@Test @MainActor func tryAgainOnlyTurnsOnWhenNothingIsMissing() async throws {
    @Sendable func left() -> [String: Any] {
        rootlessDocker().merging(["can_install": false, "install_job": job("failed", "enable", error: "The browser did not answer.")]) { $1 }
    }
    let (c, host) = client { request -> (Int, Any) in
        guard request.httpMethod == "POST" else { return (200, left()) }
        return (200, left().merging(["enabled": json(request)["enabled"] as? Bool ?? false]) { $1 })
    }
    let switcher = model(c)
    await switcher.load()
    #expect(switcher.installFailure == "The browser did not answer.")
    await switcher.retryInstall()
    #expect(posts(host).map { $0.url?.path } == [route] && switcher.status?.enabled == true && switcher.installFailure == nil)
    await switcher.turn(on: false)
    #expect(switcher.status?.enabled == false && switcher.installFailure == nil && switcher.note == BrowserBoxSwitch.turnedOff)
}

@Test @MainActor func anOlderServerIsAskedToTurnOnAsBefore() async throws {
    let refusal = "No container runtime is installed. Install Docker in rootless mode, then run this again."
    let (c, host) = client { request -> (Int, Any) in
        guard request.httpMethod == "POST" else { return (200, noRuntime()) }
        return (409, ["error": refusal])
    }
    let switcher = model(c)
    await switcher.load()
    switcher.askInstall()
    await switcher.confirmInstall()
    #expect(!switcher.confirmingInstall && posts(host).isEmpty)
    await switcher.turn(on: true)
    #expect(posts(host).map { $0.url?.path } == [route] && !switcher.confirmingInstall)
    #expect(switcher.problem == "No container runtime is installed. Install Docker in rootless mode, then turn the Browser Box on here.")
    #expect(switcher.installFailure == nil && switcher.installAnnouncement == nil)
}
