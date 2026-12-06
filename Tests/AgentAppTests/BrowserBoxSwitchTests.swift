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
