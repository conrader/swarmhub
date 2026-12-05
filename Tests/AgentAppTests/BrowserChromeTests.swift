import Foundation
import Testing
@testable import AgentApp

// The holder bot's browser can be Konrad's own Chrome on this Mac: the mode switch, pairing (the person's Allow in the
// app), and the bundled extension that Install in Chrome copies out of the app.

private let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()

private func client(_ handler: @escaping MockHTTPProtocol.Handler) -> (HerdrClient, String) {
    let (host, session) = MockHTTPProtocol.serve(handler)
    return (HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "secret-token", session: session), host)
}

private func json(_ request: URLRequest) -> [String: Any] {
    (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]) ?? [:]
}

/// What `GET /api/browser-chrome` answers (`HerdrWorkspace/src/browser_box/chrome/routes.rs`, `status_of`).
private func statusBody(mode: String = "chrome", request: Any = NSNull()) -> [String: Any] {
    [
        "mode": mode,
        "bot": "2ffd6e56-0000-4000-8000-00000000abcd",
        "paired": ["mac": "Konrad's Mac", "paired_ms": 1_764_900_000_000],
        "connected": true,
        "paused": false,
        "attached": 2,
        "pairing_request": request,
        "unpause_asked": "ana asks you to switch Pause off in Chrome.",
        "addresses": ["https://box.example.ts.net"],
        "extension_id": "mclnbopiedbapodpihmomlpoodkmlgnc",
    ]
}

@Test func olderServerHidesChrome() async throws {
    let (c, _) = client { _ in (404, Data()) }
    #expect(try await c.browserChromeStatus() == nil)
}

@Test func statusDecodes() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.url?.path == "/api/browser-chrome" {
            return (200, statusBody(request: ["id": "0123456789abcdef", "mac": "Konrad's Mac", "bot": "ana"]))
        }
        return (404, Data())
    }
    let status = try #require(try await c.browserChromeStatus())
    #expect(status.mode == .chrome)
    #expect(status.paired == .init(mac: "Konrad's Mac", pairedMs: 1_764_900_000_000))
    #expect(status.connected && !status.paused && status.attached == 2)
    #expect(status.pairingRequest == .init(id: "0123456789abcdef", mac: "Konrad's Mac", bot: "ana"))
    #expect(status.pairingRequest?.question == "Pair Chrome on Konrad's Mac with ana?")
    #expect(status.unpauseAsked == "ana asks you to switch Pause off in Chrome.")
    #expect(status.addresses == ["https://box.example.ts.net"])
    #expect(status.extensionId == "mclnbopiedbapodpihmomlpoodkmlgnc")
    #expect(status.stateLine == "Connected · in control of 2 tabs")
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(sent.httpMethod == "GET" && sent.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")

    // A mode this app does not know reads as the box; nothing paired, nothing waiting.
    let (other, _) = client { _ in
        var body = statusBody(mode: "elsewhere")
        body["paired"] = NSNull(); body["unpause_asked"] = NSNull(); body["connected"] = false; body["attached"] = 0
        return (200, body)
    }
    let unknown = try #require(try await other.browserChromeStatus())
    #expect(unknown.mode == .box && unknown.paired == nil && unknown.pairingRequest == nil && unknown.unpauseAsked == nil)
    #expect(unknown.stateLine == "Chrome isn’t connected")
}

@Test func stateLines() throws {
    func line(connected: Bool, paused: Bool, attached: Int) throws -> String {
        var body = statusBody(); body["connected"] = connected; body["paused"] = paused; body["attached"] = attached
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(BrowserChromeStatus.self, from: JSONSerialization.data(withJSONObject: body)).stateLine
    }
    #expect(try line(connected: true, paused: false, attached: 1) == "Connected · in control of 1 tab")
    #expect(try line(connected: true, paused: false, attached: 0) == "Connected")
    #expect(try line(connected: true, paused: true, attached: 3) == "Paused in Chrome")
    #expect(try line(connected: false, paused: false, attached: 0) == "Chrome isn’t connected")
}

@Test func modeIsPostedWithTheToken() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" && request.url?.path == "/api/browser-chrome/mode" { return (200, statusBody()) }
        return (404, Data())
    }
    #expect(try await c.setBrowserMode(.chrome).mode == .chrome)
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(sent.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")
    #expect(json(sent) as NSDictionary == ["mode": "chrome"] as NSDictionary)

    let (refused, _) = client { _ in (409, ["error": "Only the bot that holds the browser can use it."]) }
    await #expect(throws: HerdrClient.Failure.http(409, "Only the bot that holds the browser can use it.")) {
        try await refused.setBrowserMode(.box)
    }
}

@Test func pairingAnswerPostsAllow() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" && request.url?.path == "/api/browser-chrome/pairing/0123456789abcdef" { return (202, Data()) }
        return (404, Data())
    }
    try await c.answerChromePairing(id: "0123456789abcdef", allow: true)
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(json(sent) as NSDictionary == ["allow": true] as NSDictionary)
    #expect(sent.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")

    let (gone, _) = client { _ in (409, ["error": "No pairing waits for an answer under this id."]) }
    await #expect(throws: HerdrClient.Failure.http(409, "No pairing waits for an answer under this id.")) {
        try await gone.answerChromePairing(id: "0123456789abcdef", allow: false)
    }

    let (unpair, unpairHost) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" && request.url?.path == "/api/browser-chrome/unpair" {
            var body = statusBody(); body["paired"] = NSNull(); body["connected"] = false
            return (200, body)
        }
        return (404, Data())
    }
    let after = try await unpair.unpairChrome()
    #expect(after.paired == nil && !after.connected)
    #expect(MockHTTPProtocol.recorded(unpairHost).count == 1)
}

@Test func codeAndExpiry() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" && request.url?.path == "/api/browser-chrome/code" {
            return (200, ["code": "ABCD-2345", "expires_ms": 1_764_900_600_000])
        }
        return (404, Data())
    }
    let answer = try await c.browserChromeCode()
    #expect(answer.code == "ABCD-2345")
    #expect(answer.expires == Date(timeIntervalSince1970: 1_764_900_600))
    #expect(MockHTTPProtocol.recorded(host).first?.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")
}

@Test func serverAddressPrefersTheHttpsName() {
    let https = URL(string: "https://mini.example.ts.net")!
    let ssh = URL(string: "http://127.0.0.1:49152")!
    #expect(ChromePairing.serverAddress(addresses: ["https://box.example.ts.net", "https://other.ts.net"], base: https)
        == .address("https://box.example.ts.net"))
    #expect(ChromePairing.serverAddress(addresses: [], base: https) == .address("https://mini.example.ts.net"))
    #expect(ChromePairing.serverAddress(addresses: [], base: URL(string: "https://mini.example.ts.net:8443/")!)
        == .address("https://mini.example.ts.net:8443"))
    #expect(ChromePairing.serverAddress(addresses: [], base: ssh) == .noHTTPS)
    #expect(ChromePairing.Address.noHTTPS.text == "This server has no HTTPS address. Set up tailscale serve first.")
}

@Test func extensionIsBundled() throws {
    let folder = repoRoot.appending(path: "Resources/ChromeExtension")
    let manifest = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: folder.appending(path: "manifest.json"))) as? [String: Any])
    #expect(Set(manifest["permissions"] as? [String] ?? []) == ["debugger", "tabs", "tabGroups", "storage", "alarms"])
    #expect((manifest["permissions"] as? [String])?.count == 5)
    #expect(manifest["host_permissions"] == nil)
    // Apache-2.0 §4(a): the ported Playwright code's licence travels with the extension.
    let licence = try String(contentsOf: folder.appending(path: "LICENSE-playwright-mcp.txt"), encoding: .utf8)
    #expect(licence == (try String(contentsOf: repoRoot.appending(path: "LICENSES/playwright-mcp-LICENSE.txt"), encoding: .utf8)))
    #expect(FileManager.default.fileExists(atPath: folder.appending(path: "INSTALL.txt").path))
    // The app finds its own copy (here, the test build's resources).
    let bundled = try #require(ChromeExtensionFolder.bundled())
    #expect(FileManager.default.fileExists(atPath: bundled.appending(path: "manifest.json").path))
}

@Test func installReplacesAnOlderCopy() throws {
    let temp = FileManager.default.temporaryDirectory.appending(path: "chrome-ext-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: temp) }
    let source = temp.appending(path: "bundle/ChromeExtension")
    try FileManager.default.createDirectory(at: source, withIntermediateDirectories: true)
    try Data("{\"version\":\"2\"}".utf8).write(to: source.appending(path: "manifest.json"))
    let target = temp.appending(path: "Support/SwarmHub/ChromeExtension")
    try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
    try Data("{\"version\":\"1\"}".utf8).write(to: target.appending(path: "manifest.json"))
    try Data("old".utf8).write(to: target.appending(path: "stale.js"))

    let installed = try ChromeExtensionFolder.install(from: source, to: target)
    #expect(installed == target)
    #expect(try String(contentsOf: target.appending(path: "manifest.json"), encoding: .utf8) == "{\"version\":\"2\"}")
    #expect(!FileManager.default.fileExists(atPath: target.appending(path: "stale.js").path))
    #expect(ChromeExtensionFolder.destination.path.hasSuffix("Library/Application Support/SwarmHub/ChromeExtension"))
}

@Test func installStepsComeFromTheBundledFile() throws {
    let steps = try #require(ChromeExtensionFolder.steps(in: repoRoot.appending(path: "Resources/ChromeExtension")))
    #expect(ChromeExtensionFolder.bundledSteps == steps)
    for instruction in ["chrome://extensions", "Developer mode", "Load unpacked", "Shift-Command-G",
                        "Go to Folder", "Copy Folder Path", "Return", "Select the ChromeExtension folder"] {
        #expect(steps.contains(instruction))
    }
}

@Test func packageCopiesTheExtension() throws {
    let manifest = try String(contentsOf: repoRoot.appending(path: "Package.swift"), encoding: .utf8)
    #expect(manifest.contains(".copy(\"Resources/ChromeExtension\")"))
    let build = try String(contentsOf: repoRoot.appending(path: "scripts/build.sh"), encoding: .utf8)
    #expect(build.contains("cp -R Resources/ChromeExtension \"$BUILD_DIR/AgentApp.resources/ChromeExtension\""))
    let release = try String(contentsOf: repoRoot.appending(path: "scripts/package-release.sh"), encoding: .utf8)
    #expect(release.contains("cp -R \"$ROOT_DIR/Resources/ChromeExtension\" \"$APP_DIR/Contents/Resources/ChromeExtension\""))
    #expect(release.contains("cp \"$ROOT_DIR/THIRD-PARTY-NOTICES.md\" \"$APP_DIR/Contents/Resources/THIRD-PARTY-NOTICES.md\""))
    let preflight = try String(contentsOf: repoRoot.appending(path: "scripts/release-preflight.sh"), encoding: .utf8)
    #expect(preflight.contains("Resources/ChromeExtension"))
}

@MainActor @Test func chromeModeKeepsTheBoxScreenClosed() async throws {
    let (c, _) = client { request -> (Int, Any) in
        switch request.url?.path {
        case "/api/browser-chrome": return (200, statusBody(mode: "chrome"))
        case "/api/browser-boxes/2ffd6e56-0000-4000-8000-00000000abcd": return (200, ["state": "running"])
        default: return (404, Data())
        }
    }
    let model = BrowserBoxModel(bot: UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000ABCD")!)
    model.client = { c }
    model.reachable = { _ in true }
    await model.chrome.refresh()
    await model.refresh()
    #expect(model.chrome.status?.mode == .chrome)
    #expect(model.chromeMode)
    #expect(model.viewer.link == .idle, "no screen opens in Chrome mode")
}

@MainActor @Test func pairShowsTheCodeInChromeModeAndInstallRevealsTheFolder() async throws {
    let (c, _) = client { request -> (Int, Any) in
        switch request.url?.path {
        case "/api/browser-chrome/code": return (200, ["code": "ABCD-2345", "expires_ms": Int64((Date.now.timeIntervalSince1970 + 600) * 1000)])
        case "/api/browser-chrome":
            if request.httpMethod == "GET" { return (200, statusBody()) }
            return (404, Data())
        case "/api/browser-chrome/mode": return (200, statusBody(mode: "box"))
        default: return (404, Data())
        }
    }
    let folder = FileManager.default.temporaryDirectory.appending(path: "chrome-ext-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: folder) }
    let model = BrowserChromeModel(extensionDestination: folder)
    model.client = { c }
    await model.refresh()
    await model.pair()
    #expect(model.code?.code == "ABCD-2345" && model.code?.address == .address("https://box.example.ts.net"))
    await model.setMode(.box)
    #expect(model.code == nil, "switching away from Chrome mode ends the code display")

    var revealed: [URL] = []
    model.install = { target in
        #expect(target == folder)
        _ = try ChromeExtensionFolder.install(from: repoRoot.appending(path: "Resources/ChromeExtension"), to: target)
    }
    model.reveal = { revealed.append($0) }
    #expect(model.extensionFolder == nil)
    model.installInChrome()
    #expect(revealed == [folder])
    #expect(model.extensionFolder == folder && model.showsInstallSteps)
}

@MainActor @Test func chromeFolderActionsWorkForAnExistingCopyUntilItsManifestDisappears() throws {
    let temp = FileManager.default.temporaryDirectory.appending(path: "chrome-ext-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: temp) }
    let folder = temp.appending(path: "ChromeExtension 100%", directoryHint: .isDirectory)
    let manifest = folder.appending(path: "manifest.json")
    try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    try Data("{}".utf8).write(to: manifest)

    let model = BrowserChromeModel(extensionDestination: folder)
    var revealed: [URL] = []
    var copied: [String] = []
    model.reveal = { revealed.append($0) }
    model.copyText = { copied.append($0) }
    #expect(model.extensionFolder == folder && !model.showsInstallSteps)
    model.revealExtensionFolder()
    model.copyExtensionFolderPath()
    #expect(revealed == [folder])
    #expect(copied == [folder.path] && copied.first?.hasSuffix("/ChromeExtension 100%") == true)

    try FileManager.default.removeItem(at: manifest)
    try FileManager.default.createDirectory(at: manifest, withIntermediateDirectories: false)
    model.revealExtensionFolder()
    model.copyExtensionFolderPath()
    #expect(model.extensionFolder == nil)
    #expect(revealed.count == 1 && copied.count == 1)

    model.install = { _ in }
    model.installInChrome()
    #expect(model.problem == ChromeExtensionFolder.Failure.missingManifest.localizedDescription)
    #expect(model.extensionFolder == nil && !model.showsInstallSteps && revealed.count == 1)
}

@MainActor @Test func anOlderServerIsAskedAgainOnlyAfterFiveMinutesOrAnotherAddress() async throws {
    let (old, oldHost) = client { _ in (404, Data()) }
    let (other, otherHost) = client { _ in (404, Data()) }
    var now = Date(timeIntervalSince1970: 1_000_000)
    let model = BrowserChromeModel()
    model.now = { now }
    model.client = { old }
    await model.refresh()
    await model.refresh()
    #expect(MockHTTPProtocol.recorded(oldHost).count == 1, "a 404 is remembered")
    now += 299
    await model.refresh()
    #expect(MockHTTPProtocol.recorded(oldHost).count == 1)
    now += 2
    await model.refresh()
    #expect(MockHTTPProtocol.recorded(oldHost).count == 2, "asked again after 5 minutes")
    model.client = { other }
    await model.refresh()
    #expect(MockHTTPProtocol.recorded(otherHost).count == 1, "another server address is asked at once")
    #expect(model.status == nil)
}

@MainActor @Test func theBoxAndChromeStatusAreReadTogether() async throws {
    // Each answer waits until both requests arrived: read one after the other, the first would get a 500.
    let both: Set<String> = ["/api/browser-chrome", "/api/browser-boxes/2ffd6e56-0000-4000-8000-00000000abcd"]
    let (c, _) = client { request -> (Int, Any) in
        switch request.url?.path {
        case "/api/browser-chrome": return (200, MockHTTPProtocol.Later(until: both, status: 200, body: statusBody(mode: "box")))
        case "/api/browser-boxes/2ffd6e56-0000-4000-8000-00000000abcd":
            return (200, MockHTTPProtocol.Later(until: both, status: 200, body: ["state": "stopped"]))
        default: return (404, Data())
        }
    }
    let model = BrowserBoxModel(bot: UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000ABCD")!)
    model.client = { c }
    model.reachable = { _ in true }
    await model.poll()
    #expect(model.state == .stopped)
    #expect(model.chrome.status?.mode == .box)
}

@MainActor @Test func onlyTheHolderShowsTheChromeSection() async throws {
    let (c, _) = client { request -> (Int, Any) in
        request.url?.path == "/api/browser-chrome" ? (200, statusBody(mode: "chrome")) : (404, Data())
    }
    let holder = BrowserBoxModel(bot: UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000ABCD")!)
    holder.client = { c }
    await holder.chrome.refresh()
    #expect(holder.holdsBrowser)
    let other = BrowserBoxModel(bot: UUID())
    other.client = { c }
    await other.chrome.refresh()
    #expect(other.chrome.status != nil)
    #expect(!other.holdsBrowser, "another bot's Desktop tab has no Chrome section")
}

@MainActor @Test func anotherBotKeepsItsBoxScreenWhileTheHolderIsInChromeMode() async throws {
    let (c, _) = client { request -> (Int, Any) in
        switch request.url?.path {
        case "/api/browser-chrome": return (200, statusBody(mode: "chrome"))
        case let path? where path.hasPrefix("/api/browser-boxes/"): return (200, ["state": "running"])
        default: return (404, Data())
        }
    }
    let other = BrowserBoxModel(bot: UUID())
    other.client = { c }
    other.reachable = { _ in true }
    await other.chrome.refresh()
    #expect(other.chrome.status?.mode == .chrome)
    #expect(!other.chromeMode, "the holder's Chrome mode is not this bot's")
    let holder = BrowserBoxModel(bot: UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000ABCD")!)
    holder.client = { c }
    await holder.chrome.refresh()
    #expect(holder.chromeMode)
}
