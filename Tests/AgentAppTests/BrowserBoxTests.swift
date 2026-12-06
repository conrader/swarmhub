import Foundation
import Testing
import AppKit
@testable import AgentApp

// The Desktop tab's Browser Box: the box's state, the screen's one-time ticket, the bundled noVNC, and passwords
// imported from a Chrome export (only the ticked sites leave the Mac).

private let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
private let bot = UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000ABCD")!
private let botPath = "/api/browser-boxes/2ffd6e56-0000-4000-8000-00000000abcd"
private let goodTicket = "/desktop/session/" + String(repeating: "aZ0_-", count: 8) + "abc"

private func client(_ handler: @escaping MockHTTPProtocol.Handler) -> (HerdrClient, String) {
    let (host, session) = MockHTTPProtocol.serve(handler)
    return (HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "secret-token", session: session), host)
}

private func json(_ request: URLRequest) -> [String: Any] {
    (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]) ?? [:]
}

// MARK: State

@Test func boxStatesFromTheServer() {
    #expect(BrowserBoxState(server: "off") == .off)
    #expect(BrowserBoxState(server: "stopped") == .stopped)
    #expect(BrowserBoxState(server: "starting") == .starting)
    #expect(BrowserBoxState(server: "running") == .running)
    #expect(BrowserBoxState(server: "stopping") == .stopping)
    #expect(BrowserBoxState(server: "paused-by-elves") == .unknown("paused-by-elves"))
    #expect(BrowserBoxState.running.label == "Running" && BrowserBoxState.off.label == "Off on this server")
}

@Test func stateReadsTheRouteAndSendsTheToken() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.url?.path == botPath { return (200, ["state": "running", "runtime": "docker"]) }
        return (404, Data())
    }
    #expect(try await c.browserBoxState(bot: bot) == .running)
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(sent.httpMethod == "GET" && sent.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")
}

@Test func anOlderServerWithoutTheRoutesIsNotAnError() async throws {
    let (c, _) = client { _ in (404, Data()) }
    #expect(try await c.browserBoxState(bot: bot) == .unavailable)
}

@Test func aBotTheServerDoesNotKnowIsItsOwnState() async throws {
    let (c, _) = client { _ in (404, ["error": "Not found."]) }
    #expect(try await c.browserBoxState(bot: bot) == .unknownBot)
    #expect(BrowserBoxState.unknownBot.label.contains("isn’t set up on this server"))
    #expect(BrowserBoxState.unavailable.label.contains("isn’t available on this server"))
}

// MARK: Ticket and screen address

@Test func ticketPathsAreChecked() {
    #expect(BrowserBox.validTicketPath(goodTicket))
    #expect(!BrowserBox.validTicketPath(goodTicket + "x"))
    #expect(!BrowserBox.validTicketPath("/desktop/session/short"))
    #expect(!BrowserBox.validTicketPath("https://evil.test" + goodTicket))
    #expect(!BrowserBox.validTicketPath(goodTicket.replacingOccurrences(of: "aZ0_-", with: "aZ0/-", options: [], range: goodTicket.range(of: "aZ0_-"))))
}

@Test func socketAddressFollowsTheConnection() throws {
    #expect(BrowserBox.socketURL(path: goodTicket, base: URL(string: "http://127.0.0.1:49152")!)?.absoluteString == "ws://127.0.0.1:49152" + goodTicket)
    #expect(BrowserBox.socketURL(path: goodTicket, base: URL(string: "https://box.example.ts.net")!)?.absoluteString == "wss://box.example.ts.net" + goodTicket)
    #expect(BrowserBox.socketURL(path: "/elsewhere", base: URL(string: "http://127.0.0.1:8787")!) == nil)
    #expect(BrowserBox.screenReachable(URL(string: "http://127.0.0.1:8787")!))
    #expect(BrowserBox.screenReachable(URL(string: "http://localhost:49152")!))
    #expect(!BrowserBox.screenReachable(URL(string: "https://box.example.ts.net")!))
}

@Test func ticketAsksForControlAndChecksTheAnswer() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" && request.url?.path == botPath { return (200, ["path": goodTicket]) }
        return (404, Data())
    }
    #expect(try await c.browserBoxTicket(bot: bot, control: true) == goodTicket)
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(json(sent)["control"] as? Bool == true)

    let (bad, _) = client { _ in (200, ["path": "/desktop/session/nope"]) }
    await #expect(throws: BrowserBox.Failure.invalidTicket) { try await bad.browserBoxTicket(bot: bot, control: false) }
    let (busy, _) = client { _ in (409, ["error": "Someone else has control."]) }
    await #expect(throws: HerdrClient.Failure.http(409, "Someone else has control.")) { try await busy.browserBoxTicket(bot: bot, control: true) }
}

@Test func stopPostsToTheStopRoute() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.url?.path == botPath + "/stop" { return (200, ["state": "stopped"]) }
        return (404, Data())
    }
    #expect(try await c.stopBrowserBox(bot: bot) == .stopped)
    #expect(MockHTTPProtocol.recorded(host).first?.httpMethod == "POST")
}

// MARK: Bundled noVNC

@Test func bundledNoVNCIsTheVendoredCopy() throws {
    let app = try Data(contentsOf: repoRoot.appending(path: "Resources/BrowserBox/novnc.js"))
    let vendored = try Data(contentsOf: repoRoot.appending(path: "HerdrWorkspace/web/vendor/novnc.js"))
    #expect(app == vendored)
    for license in ["LICENSE.txt", "LICENSE.MPL-2.0", "LICENSE.BSD-2-Clause", "LICENSE.BSD-3-Clause", "LICENSE.OFL-1.1", "LICENSE.pako", "AUTHORS"] {
        #expect(FileManager.default.fileExists(atPath: repoRoot.appending(path: "Resources/BrowserBox/novnc/\(license)").path), "\(license)")
    }
    let notices = try String(contentsOf: repoRoot.appending(path: "THIRD-PARTY-NOTICES.md"), encoding: .utf8)
    #expect(notices.contains("## noVNC"))
}

@Test func noVNCModuleBecomesAPlainScript() throws {
    let module = try String(contentsOf: repoRoot.appending(path: "Resources/BrowserBox/novnc.js"), encoding: .utf8)
    let script = try #require(BrowserBox.classicScript(fromModule: module))
    #expect(!script.contains("\nexport {") && !script.contains("\nimport "))
    #expect(script.hasPrefix("window.swarmRFB = (async function(){\"use strict\";"))
    #expect(script.hasSuffix("window.RFB = RFB;\nreturn RFB;\n})();\n"))
    #expect(BrowserBox.classicScript(fromModule: "export { Other as default };") == nil)
    #expect(BrowserBox.classicScript(fromModule: "import x from 'y';\nvar RFB = 1;\nexport {\n  RFB as default\n};\n") == nil)
}

@Test func viewerPageTakesOnlyATicketPath() throws {
    let page = try String(contentsOf: repoRoot.appending(path: "Resources/BrowserBox/viewer.html"), encoding: .utf8)
    #expect(page.contains("/^\\/desktop\\/session\\/[A-Za-z0-9_-]{43}$/"))
    #expect(!page.localizedCaseInsensitiveContains("token") && !page.contains("Authorization"))
    #expect(!page.contains("<script src"))
}

@Test func viewerSwapsConnectionsBehindThePictureItShows() throws {
    let page = try String(contentsOf: repoRoot.appending(path: "Resources/BrowserBox/viewer.html"), encoding: .utf8)
    // Watching ↔ taking over opens the new connection in a hidden layer and swaps once it has drawn: no blank screen.
    #expect(page.contains("if (shown) element.className = \"next\";"))
    #expect(page.contains("#screen > div.next { visibility: hidden; }"))
    #expect(page.contains("setTimeout(swap, SWAP_AFTER_MS)"))
}

@Test @MainActor func oneBrowserBoxWindowPerBot() throws {
    let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
    let bot = UUID()
    let first = BrowserBoxWindowRequest(server: server, bot: bot, botName: "Jarvis")
    let renamed = BrowserBoxWindowRequest(server: server, bot: bot, botName: "Jarvis 2")
    // SwiftUI brings the open window with an equal value to the front instead of opening a second one.
    #expect(first == renamed && first.hashValue == renamed.hashValue && first.id == renamed.id)
    #expect(first != BrowserBoxWindowRequest(server: server, bot: UUID(), botName: "Jarvis"))
    let decoded = try JSONDecoder().decode(BrowserBoxWindowRequest.self, from: JSONEncoder().encode(first))
    #expect(decoded == first)
}

@Test @MainActor func screenHostWaitsForWindowBeforeReparentingLiveWebView() {
    _ = NSApplication.shared
    let webView = NSView(frame: NSRect(x: 0, y: 0, width: 320, height: 200))
    let firstHost = BrowserBoxScreenHost(frame: NSRect(x: 0, y: 0, width: 320, height: 200))
    let window1 = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 200), styleMask: [.titled], backing: .buffered, defer: false)
    window1.contentView = firstHost
    firstHost.attach(webView)
    #expect(webView.superview === firstHost)

    // An unattached host (before SwiftUI inserts it into the floating NSWindow) must not steal the live web view.
    let unattachedHost = BrowserBoxScreenHost(frame: .zero)
    unattachedHost.attach(webView)
    #expect(webView.superview === firstHost)

    // Once the floating window owns the new host, it smoothly reparents the exact same web view at full bounds.
    let window2 = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1000, height: 625), styleMask: [.titled], backing: .buffered, defer: false)
    unattachedHost.frame = NSRect(x: 0, y: 0, width: 1000, height: 625)
    window2.contentView = unattachedHost
    #expect(webView.superview === unattachedHost)
    #expect(webView.frame == unattachedHost.bounds)
}

// MARK: Chrome passwords export

private let export = """
\u{FEFF}name,url,username,password,note
example.com,https://example.com/login,ada,"pa,ss""word",
Bank,https://bank.test/,ada@bank.test,"line1
line2","a note, with comma"
app,android://abc@com.example/,x,y,
example.com,https://www.example.com/,grace,hunter2,
empty,https://empty.test/,someone,,
"""

@Test func chromeExportParsesQuotingNewlinesAndBOM() throws {
    let rows = try ChromePasswordExport.parse(Data(export.utf8))
    #expect(rows.count == 3)
    #expect(rows[0] == .init(url: "https://example.com/login", username: "ada", password: "pa,ss\"word"))
    #expect(rows[1].password == "line1\nline2" && rows[1].username == "ada@bank.test")
    #expect(rows[2].url == "https://www.example.com/" && rows[2].password == "hunter2")
}

@Test func chromeExportWithoutTheNoteColumn() throws {
    let rows = try ChromePasswordExport.parse(Data("name,url,username,password\r\nx,http://x.test/,u,p\r\n".utf8))
    #expect(rows == [.init(url: "http://x.test/", username: "u", password: "p")])
}

@Test func notAChromeExportIsRefused() {
    #expect(throws: ChromePasswordExport.Failure.notChromeExport) { try ChromePasswordExport.parse(Data("a,b,c\n1,2,3\n".utf8)) }
    #expect(throws: ChromePasswordExport.Failure.notChromeExport) { try ChromePasswordExport.parse(Data([0xFF, 0xFE, 0x00])) }
}

@Test func sitesGroupByHostWithoutPasswords() throws {
    let sites = ChromePasswordExport.sites(try ChromePasswordExport.parse(Data(export.utf8)))
    #expect(sites.map(\.host) == ["bank.test", "example.com", "www.example.com"])
    #expect(sites.first { $0.host == "example.com" }?.usernames == ["ada"])
    #expect(!sites.contains { $0.searchText.contains("hunter2") })
}

@Test func onlyTickedSitesAreSent() async throws {
    let rows = try ChromePasswordExport.parse(Data(export.utf8))
    let (c, host) = client { request -> (Int, Any) in
        if request.url?.path == botPath + "/passwords" { return (200, ["imported": 1, "state": "stopped"] as [String: Any]) }
        return (404, Data())
    }
    let chosen = ChromePasswordExport.rows(rows, inSites: ["www.example.com"])
    #expect(try await c.importBrowserPasswords(bot: bot, logins: chosen) == 1)
    let sent = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(sent.httpMethod == "POST" && sent.timeoutInterval >= 400)
    let logins = try #require(json(sent)["logins"] as? [[String: String]])
    #expect(logins == [["url": "https://www.example.com/", "username": "grace", "password": "hunter2"]])
}

@Test func importRefusalsAndAnOlderServer() async throws {
    let one = [ChromePasswordExport.Row(url: "https://a.test/", username: "u", password: "p")]
    let (old, _) = client { _ in (404, Data()) }
    await #expect(throws: BrowserBox.Failure.importUnsupported) { try await old.importBrowserPasswords(bot: bot, logins: one) }
    #expect(BrowserBox.Failure.importUnsupported.errorDescription == "This server’s SwarmHub is too old to import passwords.")
    let (busy, _) = client { _ in (409, ["error": "The browser box is off on this server."]) }
    await #expect(throws: HerdrClient.Failure.http(409, "The browser box is off on this server.")) { try await busy.importBrowserPasswords(bot: bot, logins: one) }
    let (unknown, _) = client { _ in (404, ["error": "Not found."]) }
    await #expect(throws: BrowserBox.Failure.unknownBot) { try await unknown.importBrowserPasswords(bot: bot, logins: one) }
}

@Test func oversizedRowsAreLeftOut() {
    let long = String(repeating: "a", count: 4097)
    let rows = ChromePasswordExport.sendable([
        .init(url: "https://ok.test/", username: "u", password: "p"),
        .init(url: "https://ok.test/", username: "u", password: long),
        .init(url: "https://ok.test/" + String(repeating: "p", count: 2048), username: "u", password: "p"),
        .init(url: "https://ok.test/", username: String(repeating: "u", count: 1025), password: "p"),
    ])
    #expect(rows.count == 1)
}

// MARK: The viewer in WebKit

/// The bundled page and noVNC load in a real web view: a ticket to a port nobody listens on ends as a closed
/// connection (noVNC ran), not as "the screen viewer did not load".
@MainActor @Test func viewerLoadsNoVNCAndReportsAClosedConnection() async throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    let listener = try #require(closedLoopbackPort())
    viewer.show(path: goodTicket, control: false, connection: URL(string: "http://127.0.0.1:\(listener)")!)
    let deadline = Date().addingTimeInterval(20)
    while Date() < deadline {
        if case .ended = viewer.link { break }
        try await Task.sleep(for: .milliseconds(50))
    }
    #expect(viewer.link == .ended(nil))
}

/// A loopback port that was free a moment ago.
private func closedLoopbackPort() -> Int? {
    let socket = Darwin.socket(AF_INET, SOCK_STREAM, 0)
    guard socket >= 0 else { return nil }
    defer { close(socket) }
    var address = sockaddr_in(sin_len: UInt8(MemoryLayout<sockaddr_in>.size), sin_family: sa_family_t(AF_INET), sin_port: 0,
                              sin_addr: in_addr(s_addr: inet_addr("127.0.0.1")), sin_zero: (0, 0, 0, 0, 0, 0, 0, 0))
    var length = socklen_t(MemoryLayout<sockaddr_in>.size)
    let bound = withUnsafeMutablePointer(to: &address) { pointer in
        pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(socket, $0, length) == 0 && getsockname(socket, $0, &length) == 0 }
    }
    return bound ? Int(UInt16(bigEndian: address.sin_port)) : nil
}
