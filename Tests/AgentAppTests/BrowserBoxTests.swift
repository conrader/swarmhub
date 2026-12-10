import Foundation
import SwiftUI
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

@MainActor @Test func statusPillAndDisconnectedCardReflectConnectionState() async {
    // Initial in-flight check: still shows Checking… with neutral dot and no disconnected card.
    #expect(BrowserBoxContent.statusLabel(state: nil, problem: nil) == "Checking…")
    #expect(BrowserBoxContent.statusDotColor(state: nil, problem: nil, link: .idle) == .secondary)
    #expect(!BrowserBoxContent.showsDisconnectedCard(state: nil, problem: nil, shownInWindow: false, chromeMode: false))

    // Failed initial check: switches to Disconnected with caution dot and shows the disconnected card.
    let lost = "The network connection was lost."
    #expect(BrowserBoxContent.statusLabel(state: nil, problem: lost) == "Disconnected")
    #expect(BrowserBoxContent.statusDotColor(state: nil, problem: lost, link: .idle) == AppColor.caution)
    #expect(BrowserBoxContent.showsDisconnectedCard(state: nil, problem: lost, shownInWindow: false, chromeMode: false))
    #expect(!BrowserBoxContent.showsDisconnectedCard(state: nil, problem: lost, shownInWindow: true, chromeMode: false))
    #expect(!BrowserBoxContent.showsDisconnectedCard(state: nil, problem: lost, shownInWindow: false, chromeMode: true))

    // Known states keep their existing pill labels, dot colors, and screen rendering.
    #expect(BrowserBoxContent.statusLabel(state: .running, problem: lost) == "Running")
    #expect(BrowserBoxContent.statusDotColor(state: .running, problem: lost, link: .idle) == AppColor.good)
    #expect(!BrowserBoxContent.showsDisconnectedCard(state: .running, problem: lost, shownInWindow: false, chromeMode: false))
    #expect(BrowserBoxContent.statusLabel(state: .stopped, problem: nil) == "Stopped")
    #expect(BrowserBoxContent.statusDotColor(state: .stopped, problem: nil, link: .idle) == .secondary)
    #expect(BrowserBoxContent.statusDotColor(state: .unavailable, problem: nil, link: .idle) == AppColor.caution)

    // End-to-end model transition: failed poll -> disconnected, then recovered poll -> running.
    let shouldFail = LockBox(true)
    let (c, _) = client { request -> (Int, Any) in
        if shouldFail.withLock({ $0 }) { return (0, URLError(.networkConnectionLost)) }
        if request.url?.path == botPath { return (200, ["state": "running", "runtime": "docker"]) }
        return (404, Data())
    }
    let model = BrowserBoxModel(bot: bot)
    model.client = { c }
    model.reachable = { _ in false }
    await model.poll()
    #expect(model.state == nil && model.problem != nil)
    #expect(BrowserBoxContent.statusLabel(state: model.state, problem: model.problem) == "Disconnected")
    #expect(BrowserBoxContent.showsDisconnectedCard(state: model.state, problem: model.problem, shownInWindow: false, chromeMode: false))

    shouldFail.withLock { $0 = false }
    await model.poll()
    #expect(model.state == .running && model.problem == nil)
    #expect(BrowserBoxContent.statusLabel(state: model.state, problem: model.problem) == "Running")
    #expect(!BrowserBoxContent.showsDisconnectedCard(state: model.state, problem: model.problem, shownInWindow: false, chromeMode: false))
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

// MARK: Browser Box files

@Test func browserBoxFilesClientRoundTripAndEncoding() async throws {
    let payload = Data([0x25, 0x50, 0x44, 0x46, 0x00, 0xFF, 0x10])
    let fileName = "faktura #1 + zażółć.pdf"
    let encoded = HerdrClient.encodedBoxFileName(fileName)
    #expect(!encoded.contains("#") && !encoded.contains("+") && !encoded.contains(" ") && encoded.allSatisfy(\.isASCII))

    let (c, host) = client { request -> (Int, Any) in
        let urlString = request.url?.absoluteString ?? ""
        if request.httpMethod == "GET", request.url?.path == botPath + "/files" {
            return (200, [
                "files": [["name": fileName, "size": payload.count, "modified_ms": 1_700_000_000_000]],
                "total_bytes": payload.count,
                "max_file_bytes": 52_428_800,
                "max_total_bytes": 536_870_912,
            ])
        }
        if request.httpMethod == "POST", urlString.contains("/files?name=\(encoded)") {
            return (200, ["name": fileName, "size": request.bodyData?.count ?? 0, "modified_ms": 1_700_000_000_000])
        }
        if request.httpMethod == "GET", urlString.hasSuffix("/files/\(encoded)") {
            return (200, payload)
        }
        if request.httpMethod == "DELETE", urlString.hasSuffix("/files/\(encoded)") {
            return (200, ["deleted": true])
        }
        return (404, Data())
    }

    let uploaded = try await c.uploadBrowserBoxFile(bot: bot, name: fileName, data: payload)
    #expect(uploaded.name == fileName && uploaded.size == Int64(payload.count))
    let listed = try await c.browserBoxFiles(bot: bot)
    #expect(listed.files.map(\.name) == [fileName] && listed.totalBytes == Int64(payload.count))
    let downloaded = try await c.downloadBrowserBoxFile(bot: bot, name: fileName)
    #expect(downloaded == payload)
    try await c.deleteBrowserBoxFile(bot: bot, name: fileName)

    let uploadReq = try #require(MockHTTPProtocol.recorded(host).first)
    #expect(uploadReq.value(forHTTPHeaderField: "Content-Type") == "application/octet-stream")
    #expect(uploadReq.bodyData == payload)

    let (older, _) = client { _ in (404, Data()) }
    await #expect(throws: BrowserBox.Failure.filesUnsupported) { try await older.browserBoxFiles(bot: bot) }
}

@MainActor @Test func browserBoxModelHandlesFilesAndDegradesOnOlderServers() async throws {
    let (olderClient, _) = client { _ in (404, Data()) }
    let olderModel = BrowserBoxModel(bot: bot)
    olderModel.client = { olderClient }
    await olderModel.refreshFiles()
    #expect(!olderModel.filesSupported && olderModel.filesProblem == nil)

    let payload = Data("hello-box".utf8)
    let tmpDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: tmpDir) }
    let source = tmpDir.appendingPathComponent("note.txt")
    let destination = tmpDir.appendingPathComponent("saved.txt")
    try payload.write(to: source)

    let box = LockBox<[String: Data]>([:])
    let (c, _) = client { request -> (Int, Any) in
        if request.httpMethod == "GET", request.url?.path == botPath + "/files" {
            let items = box.withLock { store in
                store.map { ["name": $0.key, "size": $0.value.count, "modified_ms": 1_700_000_000_000] as [String: Any] }
            }
            let total = box.withLock { $0.values.reduce(0) { $0 + $1.count } }
            return (200, ["files": items, "total_bytes": total, "max_file_bytes": 52_428_800, "max_total_bytes": 536_870_912])
        }
        if request.httpMethod == "POST", request.url?.path == botPath + "/files",
           let name = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?.queryItems?.first(where: { $0.name == "name" })?.value {
            let data = request.bodyData ?? Data()
            box.withLock { $0[name] = data }
            return (200, ["name": name, "size": data.count, "modified_ms": 1_700_000_000_000])
        }
        if request.httpMethod == "GET", let name = request.url?.lastPathComponent,
           let data = box.withLock({ $0[name] }) {
            return (200, data)
        }
        if request.httpMethod == "DELETE", let name = request.url?.lastPathComponent {
            box.withLock { _ = $0.removeValue(forKey: name) }
            return (200, ["deleted": true])
        }
        return (404, ["error": "That file is not in the Browser Box."])
    }

    let model = BrowserBoxModel(bot: bot)
    model.client = { c }
    await model.uploadFiles([source])
    #expect(model.files.map(\.name) == ["note.txt"])
    let file = try #require(model.files.first)
    await model.downloadFile(file, to: destination)
    #expect(try Data(contentsOf: destination) == payload)
    await model.deleteFile(file)
    #expect(model.files.isEmpty)
}

private final class LockBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T
    init(_ value: T) { self.value = value }
    func withLock<R>(_ body: (inout T) -> R) -> R {
        lock.lock(); defer { lock.unlock() }
        return body(&value)
    }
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

// MARK: Clipboard bridge & stationary clicks

@Test func boxInitEnablesRFBCutTextForChromeClipboard() throws {
    let script = try String(contentsOf: repoRoot.appending(path: "HerdrWorkspace/browser-box/box-init.sh"), encoding: .utf8)
    #expect(script.contains("-AcceptCutText=1 -SendCutText=1"))
    #expect(!script.contains("-AcceptCutText=0"))
    #expect(!script.contains("-SendCutText=0"))
}

@Test func viewerWiresClipboardAndStuckCaptureRecovery() throws {
    let page = try String(contentsOf: repoRoot.appending(path: "Resources/BrowserBox/viewer.html"), encoding: .utf8)
    #expect(page.contains("current.addEventListener(\"clipboard\""))
    #expect(page.contains("rfb.clipboardPasteFrom(capped)"))
    #expect(page.contains("sendCtrlShortcut"))
    #expect(page.contains("pasteAndTrigger"))
    #expect(page.contains("noVNC_mouse_capture_elem"))
    #expect(page.contains("releaseStuckCapture"))
}

@MainActor @Test func viewerClipboardBridgeSyncsBothWaysAndDeduplicates() {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    var scripts: [String] = []
    var macText: String? = "hello from mac"
    var macChangeCount = 1
    var written: [String] = []

    viewer.evaluateJS = { scripts.append($0) }
    viewer.readPasteboard = { (macText, macChangeCount) }
    viewer.writePasteboard = { text in
        written.append(text)
        macText = text
        macChangeCount += 1
        return macChangeCount
    }

    // Remote clipboard events are ignored while watching.
    viewer.received(["event": "ready"])
    viewer.received(["event": "connect", "control": false])
    viewer.received(["event": "clipboard", "text": "from linux while watching"])
    #expect(written.isEmpty)
    #expect(scripts.allSatisfy { !$0.contains("pasteText") })

    // Taking control syncs the Mac clipboard into the remote browser.
    viewer.received(["event": "connect", "control": true])
    #expect(scripts.contains { $0.contains("pasteText(\"hello from mac\")") })

    // Remote clipboard writes to NSPasteboard once and ignores duplicates.
    viewer.received(["event": "clipboard", "text": "copied in linux chrome"])
    viewer.received(["event": "clipboard", "text": "copied in linux chrome"])
    #expect(written == ["copied in linux chrome"])

    // Non-text pasteboard change on Mac clears lastSyncedClipboardText so re-copying the same text from remote writes it back.
    macText = nil
    macChangeCount += 1
    viewer.syncClipboardToRemote()
    viewer.received(["event": "clipboard", "text": "copied in linux chrome"])
    #expect(written == ["copied in linux chrome", "copied in linux chrome"])

    // Oversized remote clipboard text is capped.
    let huge = String(repeating: "a", count: BrowserBoxViewer.maxClipboardCharacters + 500)
    viewer.received(["event": "clipboard", "text": huge])
    #expect(written.last?.count == BrowserBoxViewer.maxClipboardCharacters)
}

@MainActor @Test func viewerTranslatesCommandShortcutsAndEditActionsToLinuxCtrl() throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    var scripts: [String] = []
    var macText: String? = "initial"
    var macChangeCount = 1

    viewer.evaluateJS = { scripts.append($0) }
    viewer.readPasteboard = { (macText, macChangeCount) }

    func keyDown(_ key: String, flags: NSEvent.ModifierFlags = .command) throws -> NSEvent {
        try #require(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: flags,
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            characters: key,
            charactersIgnoringModifiers: key,
            isARepeat: false,
            keyCode: 0
        ))
    }

    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
        styleMask: [.titled],
        backing: .buffered,
        defer: false
    )
    let container = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
    let otherField = NSTextField(frame: NSRect(x: 0, y: 0, width: 100, height: 24))
    viewer.webView.frame = NSRect(x: 0, y: 24, width: 400, height: 276)
    container.addSubview(otherField)
    container.addSubview(viewer.webView)
    window.contentView = container

    // Not controlling: BrowserBoxViewer does not intercept Cmd+C/V even when webView is firstResponder.
    viewer.received(["event": "ready"])
    viewer.received(["event": "connect", "control": false])
    window.makeFirstResponder(viewer.webView)
    scripts.removeAll()
    _ = viewer.webView.performKeyEquivalent(with: try keyDown("c"))
    _ = viewer.webView.performKeyEquivalent(with: try keyDown("v"))
    #expect(scripts.isEmpty)

    // Controlling, but another view is firstResponder: Cmd+C/V must NOT be stolen by BrowserBoxWebView.
    viewer.received(["event": "connect", "control": true])
    window.makeFirstResponder(otherField)
    scripts.removeAll()
    #expect(!viewer.webView.performKeyEquivalent(with: try keyDown("c")))
    #expect(!viewer.webView.performKeyEquivalent(with: try keyDown("v")))
    #expect(scripts.isEmpty)

    // Controlling with BrowserBoxWebView as firstResponder: Cmd+C/X/A translate to Linux Ctrl+C/X/A without leaking Meta.
    window.makeFirstResponder(viewer.webView)
    scripts.removeAll()

    #expect(viewer.webView.performKeyEquivalent(with: try keyDown("c")))
    #expect(viewer.webView.performKeyEquivalent(with: try keyDown("x")))
    #expect(viewer.webView.performKeyEquivalent(with: try keyDown("a")))
    #expect(scripts.contains { $0.contains("sendCtrlShortcut(\"c\")") })
    #expect(scripts.contains { $0.contains("sendCtrlShortcut(\"x\")") })
    #expect(scripts.contains { $0.contains("sendCtrlShortcut(\"a\")") })

    // Cmd+V pushes updated Mac pasteboard before sending Ctrl+V.
    scripts.removeAll()
    macText = "fresh mac paste"
    macChangeCount += 1
    #expect(viewer.webView.performKeyEquivalent(with: try keyDown("v")))
    #expect(scripts.contains { $0.contains("pasteAndTrigger(\"fresh mac paste\", 80)") })

    // Edit menu paste:/copy: responder actions also route when controlling.
    scripts.removeAll()
    viewer.webView.copy(nil)
    viewer.webView.paste(nil)
    #expect(scripts.contains { $0.contains("sendCtrlShortcut(\"c\")") })
    #expect(scripts.contains { $0.contains("pasteAndTrigger(\"fresh mac paste\", 20)") })
}

@MainActor @Test func webViewAcceptsFirstMouseAndDoesNotDragWindow() {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    #expect(viewer.webView.acceptsFirstMouse(for: nil))
    #expect(!viewer.webView.mouseDownCanMoveWindow)
}

@MainActor @Test func stationaryClickInViewerDispatchesMouseDownAndUpWithoutPriorMove() async throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    let readyExpectation = LockBox(false)
    let listener = try #require(closedLoopbackPort())
    viewer.show(path: goodTicket, control: false, connection: URL(string: "http://127.0.0.1:\(listener)")!)
    let deadline = Date().addingTimeInterval(10)
    while Date() < deadline {
        let loaded = try? await viewer.webView.evaluateJavaScript("typeof window.swarmBox === 'object'") as? Bool
        if loaded == true { readyExpectation.withLock { $0 = true }; break }
        try await Task.sleep(for: .milliseconds(50))
    }
    #expect(readyExpectation.withLock { $0 })

    // Simulate a dangling capture overlay (e.g. missed mouseup) and verify a stationary mousedown directly on
    // #noVNC_mouse_capture_elem (without a prior window blur) recovers and forwards mousedown to the canvas.
    let result = try await viewer.webView.evaluateJavaScript("""
    (() => {
      window.RFB = function(target) {
        const canvas = document.createElement('canvas');
        canvas.width = 400; canvas.height = 300;
        target.appendChild(canvas);
        this._canvas = canvas;
        this.viewOnly = false;
        this.addEventListener = () => {};
        this.disconnect = () => {};
      };
      window.swarmBox.connect('/desktop/session/' + 'A'.repeat(43), true);
      const canvas = document.querySelector('#screen canvas');
      const proxy = document.createElement('div');
      proxy.id = 'noVNC_mouse_capture_elem';
      proxy.style.cssText = 'position:fixed;inset:0;z-index:10000;';
      let released = false, proxyDownCount = 0;
      proxy.addEventListener('mouseup', () => { released = true; proxy.style.display = 'none'; });
      proxy.addEventListener('mousedown', () => { proxyDownCount++; });
      document.body.appendChild(proxy);
      let downCount = 0, upCount = 0;
      canvas.addEventListener('mousedown', () => downCount++);
      canvas.addEventListener('mouseup', () => upCount++);
      proxy.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true, buttons: 1, clientX: 50, clientY: 50 }));
      canvas.dispatchEvent(new MouseEvent('mouseup', { bubbles: true, buttons: 0, clientX: 50, clientY: 50 }));
      return { released, proxyDownCount, downCount, upCount };
    })()
    """) as? [String: Any]
    #expect(result?["released"] as? Bool == true)
    #expect(result?["proxyDownCount"] as? Int == 0)
    #expect(result?["downCount"] as? Int == 1)
    #expect(result?["upCount"] as? Int == 1)
}

@MainActor @Test func takeoverSendsStationaryClickAndDragThroughNoVNC() async throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    viewer.webView.frame = NSRect(x: 0, y: 0, width: 400, height: 300)
    // The empty ticket loads the app's page without opening a screen connection.
    viewer.show(path: "", control: false, connection: URL(string: "http://127.0.0.1:9")!)
    let deadline = Date().addingTimeInterval(10)
    while Date() < deadline {
        if (try? await viewer.webView.evaluateJavaScript("typeof window.RFB === 'function'") as? Bool) == true { break }
        try await Task.sleep(for: .milliseconds(50))
    }
    let result = try #require(try await viewer.webView.evaluateJavaScript("""
    (() => {
      // Supply two in-process RFB servers to the real viewer, without listening on a port.
      const packets = [];
      let socket;
      let rfb;
      window.RFB = class extends window.RFB {
        constructor(...args) {
          super(...args);
          rfb = this;
        }
      };
      window.WebSocket = class {
        constructor() { socket = this; }
        binaryType = '';
        protocol = '';
        readyState = 'connecting';
        onerror = null;
        onmessage = null;
        onopen = null;
        send(bytes) {
          if (bytes.length === 6 && bytes[0] === 5) {
            packets.push([bytes[1], bytes[2] * 256 + bytes[3], bytes[4] * 256 + bytes[5]]);
          }
        }
        close() { this.readyState = 'closed'; this.onclose({code: 1000}); }
      };
      const screen = document.getElementById('screen');
      screen.style.cssText = 'width:200px;height:150px;left:20px;top:10px';
      function open(control) {
        window.swarmBox.connect('/desktop/session/' + 'A'.repeat(43), control);
        socket.readyState = 'open';
        socket.onopen();
        const receive = (bytes) => socket.onmessage({data: new Uint8Array(bytes).buffer});
        receive(new TextEncoder().encode('RFB 003.008\\n'));
        receive([1, 1]); // None security
        receive([0, 0, 0, 0]); // SecurityResult
        receive([1, 144, 1, 44, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
        return screen.firstElementChild.querySelector('canvas');
      }
      function mouse(target, type, buttons, x, y = 30) {
        target.dispatchEvent(new MouseEvent(type, {
          bubbles: true, cancelable: true, buttons, clientX: x, clientY: y
        }));
      }
      const watch = open(false);
      mouse(watch, 'mousedown', 1, 50);
      const watchingCapture = document.captureElement !== null;
      window.swarmBox.disconnect();
      const canvas = open(true);
      mouse(canvas, 'mousedown', 1, 50);
      // A stationary release can land on the canvas before hit testing the new overlay.
      mouse(canvas, 'mouseup', 0, 50);
      const stationaryCapture = document.captureElement !== null;
      const click = packets.splice(0);
      // The next press should hit the canvas without recovery moving the remote pointer.
      mouse(document.elementFromPoint(50, 30), 'mousedown', 1, 50);
      mouse(canvas, 'mouseup', 0, 50);
      const nextClick = packets.splice(0);

      mouse(canvas, 'mousedown', 1, 50);
      const proxy = document.getElementById('noVNC_mouse_capture_elem');
      mouse(proxy, 'mousemove', 1, 60);
      mouse(proxy, 'mousemove', 1, 70);
      mouse(proxy, 'mouseup', 0, 70);
      const drag = packets.splice(0);

      mouse(canvas, 'mousedown', 1, 50);
      const beforeWatching = packets.splice(0);
      rfb.viewOnly = true;
      // Press right while watching, then release the previously forwarded left button.
      mouse(canvas, 'mousedown', 3, 50);
      mouse(proxy, 'mouseup', 2, 50);
      const releasedWhileWatchingCapture = document.captureElement !== null;
      const whileWatching = packets.splice(0);
      rfb.viewOnly = false;
      mouse(canvas, 'mousemove', 2, 55);
      rfb._flushMouseMoveTimer(rfb._mousePos.x, rfb._mousePos.y);
      const afterWatching = packets.splice(0);

      mouse(canvas, 'mousedown', 1, 50);
      window.swarmBox.disconnect();
      return {
        watchingCapture, stationaryCapture, releasedWhileWatchingCapture,
        disconnectedCapture: document.captureElement !== null,
        click, nextClick, drag, beforeWatching, whileWatching, afterWatching
      };
    })()
    """) as? [String: Any])
    #expect(result["watchingCapture"] as? Bool == false)
    #expect(result["stationaryCapture"] as? Bool == false)
    #expect(result["disconnectedCapture"] as? Bool == false)
    #expect(result["click"] as? [[Int]] == [[1, 60, 40], [0, 60, 40]])
    #expect(result["nextClick"] as? [[Int]] == [[1, 60, 40], [0, 60, 40]])
    #expect(result["drag"] as? [[Int]] == [[1, 60, 40], [1, 80, 40], [1, 100, 40], [0, 100, 40]])
    #expect(result["beforeWatching"] as? [[Int]] == [[1, 60, 40]])
    #expect(result["whileWatching"] as? [[Int]] == [])
    #expect(result["releasedWhileWatchingCapture"] as? Bool == false)
    #expect(result["afterWatching"] as? [[Int]] == [[0, 70, 40]])
}

// MARK: Passkeys & 2FA client models

@Test func passkeysAndTotpClientDecodeAndSendExpectedRoutes() async throws {
    let botKeysPath = "/api/bots/2ffd6e56-0000-4000-8000-00000000abcd/browser-box"
    let (c, host) = client { request -> (Int, Any) in
        let path = request.url?.path ?? ""
        if request.httpMethod == "GET", path == botKeysPath + "/keys" {
            return (200, [
                "passkeys": [[
                    "id": "AbCd+Ef/Gh==",
                    "rpId": "github.com",
                    "userName": "konrad",
                    "signCount": 4,
                    "createdAtMs": 1_700_000_000_000,
                    "lastUsedAtMs": 1_700_000_500_000
                ]],
                "totp": [[
                    "id": "totp-1",
                    "issuer": "GitHub",
                    "account": "konrad@acme.io",
                    "digits": 6,
                    "period": 30,
                    "createdAtMs": 1_700_000_000_000
                ]]
            ])
        }
        if request.httpMethod == "POST", path == botKeysPath + "/totp" {
            return (200, [
                "id": "totp-2",
                "issuer": "Stripe",
                "account": "ops@acme.io",
                "digits": 8,
                "period": 30,
                "createdAtMs": 1_700_000_100_000
            ])
        }
        if request.httpMethod == "GET", path == botKeysPath + "/totp/totp-1/code" {
            return (200, [
                "id": "totp-1",
                "issuer": "GitHub",
                "account": "konrad@acme.io",
                "code": "482910",
                "secondsRemaining": 17,
                "period": 30,
                "digits": 6
            ])
        }
        if request.httpMethod == "POST", path == botKeysPath + "/totp/totp-1/type" {
            return (200, ["typed": true, "secondsRemaining": 17])
        }
        if request.httpMethod == "DELETE", path.hasPrefix(botKeysPath + "/passkeys/") || path == botKeysPath + "/totp/totp-1" {
            return (200, ["deleted": true])
        }
        return (404, Data())
    }

    let keys = try await c.browserBoxKeys(bot: bot)
    #expect(keys.passkeys.count == 1)
    #expect(keys.passkeys[0].id == "AbCd+Ef/Gh==")
    #expect(keys.passkeys[0].rpId == "github.com")
    #expect(keys.passkeys[0].userName == "konrad")
    #expect(keys.passkeys[0].signCount == 4)
    #expect(keys.totp.count == 1)
    #expect(keys.totp[0].issuer == "GitHub")

    let added = try await c.addBrowserBoxTotpUri(bot: bot, uri: "otpauth://totp/Stripe:ops@acme.io?secret=JBSWY3DPEHPK3PXP")
    #expect(added.id == "totp-2")
    #expect(added.digits == 8)

    let code = try await c.browserBoxTotpCode(bot: bot, totpId: "totp-1")
    #expect(code.code == "482910")
    #expect(code.secondsRemaining == 17)
    #expect(BrowserBoxKeysSheet.formattedCode(code.code) == "482 910")
    #expect(BrowserBoxKeysSheet.formattedCode("12345678") == "1234 5678")

    try await c.typeBrowserBoxTotpCode(bot: bot, totpId: "totp-1")
    try await c.deleteBrowserBoxPasskey(bot: bot, credentialId: "AbCd+Ef/Gh==")
    try await c.deleteBrowserBoxTotp(bot: bot, totpId: "totp-1")

    let recorded = MockHTTPProtocol.recorded(host)
    #expect(recorded.contains { $0.httpMethod == "DELETE" && ($0.url?.absoluteString.contains("AbCd%2BEf%2FGh%3D%3D") == true) })
}

@MainActor @Test func keysModelManagesPasskeysAndTotpLifecycle() async throws {
    let passkeys = LockBox([[
        "id": "pk-1",
        "rpId": "cloudflare.com",
        "userName": "ops@acme.io",
        "signCount": 1,
        "createdAtMs": 1_700_000_000_000
    ] as [String: Any]])
    let totps = LockBox<[[String: Any]]>([])

    let (c, _) = client { request -> (Int, Any) in
        let path = request.url?.path ?? ""
        if request.httpMethod == "GET", path.hasSuffix("/browser-box/keys") {
            return (200, [
                "passkeys": passkeys.withLock { $0 },
                "totp": totps.withLock { $0 }
            ])
        }
        if request.httpMethod == "POST", path.hasSuffix("/browser-box/totp") {
            let entry: [String: Any] = [
                "id": "t-1",
                "issuer": "GitHub",
                "account": "konrad",
                "digits": 6,
                "period": 30,
                "createdAtMs": 1_700_000_000_000
            ]
            totps.withLock { $0.append(entry) }
            return (200, entry)
        }
        if request.httpMethod == "GET", path.hasSuffix("/browser-box/totp/t-1/code") {
            return (200, [
                "id": "t-1",
                "issuer": "GitHub",
                "account": "konrad",
                "code": "654321",
                "secondsRemaining": 22,
                "period": 30,
                "digits": 6
            ])
        }
        if request.httpMethod == "DELETE", path.hasSuffix("/passkeys/pk-1") {
            passkeys.withLock { $0.removeAll() }
            return (200, ["deleted": true])
        }
        if request.httpMethod == "DELETE", path.hasSuffix("/totp/t-1") {
            totps.withLock { $0.removeAll() }
            return (200, ["deleted": true])
        }
        return (404, ["error": "Not found"])
    }

    let keysModel = BrowserBoxKeysModel(bot: bot) { c }
    await keysModel.refresh()
    #expect(keysModel.passkeys.count == 1)
    #expect(keysModel.totp.isEmpty)

    let added = await keysModel.addTotpUri("otpauth://totp/GitHub:konrad?secret=JBSWY3DPEHPK3PXP")
    #expect(added)
    #expect(keysModel.totp.count == 1)
    #expect(keysModel.codes["t-1"]?.code == "654321")

    await keysModel.deletePasskey(keysModel.passkeys[0])
    #expect(keysModel.passkeys.isEmpty)

    await keysModel.deleteTotp(keysModel.totp[0])
    #expect(keysModel.totp.isEmpty)
    #expect(keysModel.codes.isEmpty)
}

// MARK: Full-window expand, Escape collapse, and rendering optimizations

@MainActor @Test func expandedBrowserBoxStateTransitionsAndHolderGuards() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: "srv-1", name: "Studio", kind: .local, address: "")
    let botA = UUID()
    let botB = UUID()
    let reqA = BrowserBoxWindowRequest(server: server, bot: botA, botName: "Jarvis")
    let reqB = BrowserBoxWindowRequest(server: server, bot: botB, botName: "Apex")

    #expect(store.expandedBrowserBox == nil)

    // Expand and collapse cleanly.
    store.expandBrowserBox(reqA)
    #expect(store.expandedBrowserBox == reqA)
    store.collapseBrowserBox()
    #expect(store.expandedBrowserBox == nil)

    // Toggle expands then collapses.
    store.toggleExpandedBrowserBox(reqA)
    #expect(store.expandedBrowserBox == reqA)
    store.toggleExpandedBrowserBox(reqA)
    #expect(store.expandedBrowserBox == nil)

    // Ignored when a floating window is already open for that bot.
    store.browserBoxWindows.insert(botA)
    store.expandBrowserBox(reqA)
    #expect(store.expandedBrowserBox == nil)
    store.browserBoxWindows.remove(botA)

    // Expanding succeeds again once floating window closes, and switching holder auto-collapses.
    store.expandBrowserBox(reqA)
    #expect(store.expandedBrowserBox == reqA)
    store.browserBoxBots[server.id] = .bot(botB.uuidString.lowercased())
    #expect(store.expandedBrowserBox == nil)

    // Switching to another bot request directly replaces cleanly.
    store.browserBoxBots[server.id] = .everyBot
    store.expandBrowserBox(reqA)
    store.toggleExpandedBrowserBox(reqB)
    #expect(store.expandedBrowserBox == reqB)
}

@MainActor @Test func canvasDoubleClickExpandsOnlyWhenWatchingAndNeverInTakeControl() throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    var toggles = 0
    viewer.onCanvasDoubleClick = { toggles += 1 }

    func mouseDown(clicks: Int, flags: NSEvent.ModifierFlags = []) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: NSPoint(x: 40, y: 40),
            modifierFlags: flags,
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            eventNumber: 0,
            clickCount: clicks,
            pressure: 1
        ))
    }

    // Watching mode: single click ignored, modified double-click ignored, plain double-click toggles expand.
    viewer.received(["event": "ready"])
    viewer.received(["event": "connect", "control": false])
    #expect(!viewer.handleCanvasMouseDown(try mouseDown(clicks: 1)))
    #expect(!viewer.handleCanvasMouseDown(try mouseDown(clicks: 2, flags: .command)))
    #expect(!viewer.handleCanvasMouseDown(try mouseDown(clicks: 2, flags: .shift)))
    #expect(toggles == 0)

    #expect(viewer.handleCanvasMouseDown(try mouseDown(clicks: 2)))
    #expect(toggles == 1)
    // Link remains watching (double-click never switches into Take Control).
    #expect(viewer.link == .watching)

    // Take Control mode: double-click MUST pass through to remote webpage for word selection.
    viewer.received(["event": "connect", "control": true])
    #expect(viewer.link == .controlling)
    #expect(!viewer.handleCanvasMouseDown(try mouseDown(clicks: 2)))
    #expect(toggles == 1)

    // Returning to watching re-enables double-click expand/collapse.
    viewer.received(["event": "connect", "control": false])
    #expect(viewer.handleCanvasMouseDown(try mouseDown(clicks: 2)))
    #expect(toggles == 2)
}

@MainActor @Test func escapeMonitorCollapsesExpandedOverlayAndRestoresFocus() throws {
    _ = NSApplication.shared

    func keyDown(keyCode: UInt16, chars: String = "", flags: NSEvent.ModifierFlags = [], windowNumber: Int) throws -> NSEvent {
        try #require(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: flags,
            timestamp: 0,
            windowNumber: windowNumber,
            context: nil,
            characters: chars,
            charactersIgnoringModifiers: chars,
            isARepeat: false,
            keyCode: keyCode
        ))
    }

    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 800, height: 600),
        styleMask: [.titled],
        backing: .buffered,
        defer: false
    )
    let otherWindow = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
        styleMask: [.titled],
        backing: .buffered,
        defer: false
    )
    let container = NSView(frame: NSRect(x: 0, y: 0, width: 800, height: 600))
    let composer = NSTextView(frame: NSRect(x: 0, y: 0, width: 300, height: 40))
    let overlayButton = NSButton(frame: NSRect(x: 0, y: 60, width: 100, height: 30))
    container.addSubview(composer)
    container.addSubview(overlayButton)
    window.contentView = container

    // Focus starts on the chat composer before expanding.
    #expect(window.makeFirstResponder(composer))
    #expect(window.firstResponder === composer)

    var collapsed = 0
    let monitor = BrowserBoxExpandEscapeMonitor()
    monitor.attach(to: window) { collapsed += 1 }

    // Simulate focus moving inside the overlay.
    window.makeFirstResponder(overlayButton)
    #expect(window.firstResponder === overlayButton)

    // Non-Escape key passes through.
    let letter = try keyDown(keyCode: 0, chars: "a", windowNumber: window.windowNumber)
    #expect(monitor.handleKeyDown(letter) === letter)
    #expect(collapsed == 0)

    // Modified Escape (Cmd+Esc) passes through.
    let cmdEsc = try keyDown(keyCode: BrowserBoxExpandEscapeMonitor.escapeKeyCode, flags: .command, windowNumber: window.windowNumber)
    #expect(monitor.handleKeyDown(cmdEsc) === cmdEsc)
    #expect(collapsed == 0)

    // Escape in another window passes through (when a WindowServer connection assigns distinct window numbers).
    if otherWindow.windowNumber != 0, otherWindow.windowNumber != window.windowNumber {
        let otherEsc = try keyDown(keyCode: BrowserBoxExpandEscapeMonitor.escapeKeyCode, windowNumber: otherWindow.windowNumber)
        #expect(monitor.handleKeyDown(otherEsc) === otherEsc)
        #expect(collapsed == 0)
    }

    // Plain Escape on the overlay's window is consumed, triggers collapse, and restores composer focus cleanly.
    let esc = try keyDown(keyCode: BrowserBoxExpandEscapeMonitor.escapeKeyCode, windowNumber: window.windowNumber)
    #expect(monitor.handleKeyDown(esc) == nil)
    #expect(collapsed == 1)
    #expect(window.firstResponder === composer)
}

@MainActor @Test func reparentingLiveWebViewBetweenInspectorAndOverlayTriggersRefitWithoutReconnect() {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    var scripts: [String] = []
    viewer.evaluateJS = { scripts.append($0) }
    viewer.received(["event": "ready"])

    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 1200, height: 800),
        styleMask: [.titled],
        backing: .buffered,
        defer: false
    )
    let root = NSView(frame: NSRect(x: 0, y: 0, width: 1200, height: 800))
    let inspectorHost = BrowserBoxScreenHost(frame: NSRect(x: 840, y: 400, width: 340, height: 212))
    let overlayHost = BrowserBoxScreenHost(frame: NSRect(x: 20, y: 40, width: 1160, height: 725))
    root.addSubview(inspectorHost)
    window.contentView = root

    // Initial mount in inspector.
    inspectorHost.attach(viewer.webView)
    #expect(viewer.webView.superview === inspectorHost)
    #expect(viewer.webView.frame == inspectorHost.bounds)

    // Expand into full-window overlay in the same NSWindow: exact same live webView reparents and refits.
    scripts.removeAll()
    root.addSubview(overlayHost)
    overlayHost.attach(viewer.webView)
    #expect(viewer.webView.superview === overlayHost)
    #expect(viewer.webView.frame == overlayHost.bounds)
    #expect(scripts.contains { $0.contains("swarmBox.refit") })

    // Collapse back to inspector: exact same live webView moves back and refits.
    scripts.removeAll()
    overlayHost.removeFromSuperview()
    inspectorHost.attach(viewer.webView)
    #expect(viewer.webView.superview === inspectorHost)
    #expect(viewer.webView.frame == inspectorHost.bounds)
    #expect(scripts.contains { $0.contains("swarmBox.refit") })
}

@Test func viewerWiresRenderingOptimizationsAndContinuousUpdatesPause() throws {
    let page = try String(contentsOf: repoRoot.appending(path: "Resources/BrowserBox/viewer.html"), encoding: .utf8)
    #expect(page.contains("createImageBitmap"))
    #expect(page.contains("requestAnimationFrame"))
    #expect(page.contains("enableContinuousUpdates"))
    #expect(page.contains("function refit()"))
    #expect(page.contains("current.qualityLevel = 6"))
}

@MainActor @Test func viewerRuntimeCoalescesFlipsRefitsAndPausesContinuousUpdates() async throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    let listener = try #require(closedLoopbackPort())
    viewer.show(path: goodTicket, control: false, connection: URL(string: "http://127.0.0.1:\(listener)")!)
    let deadline = Date().addingTimeInterval(10)
    var ready = false
    while Date() < deadline {
        if (try? await viewer.webView.evaluateJavaScript("typeof window.swarmBox === 'object'") as? Bool) == true {
            ready = true
            break
        }
        try await Task.sleep(for: .milliseconds(50))
    }
    #expect(ready)

    let result = try await viewer.webView.evaluateJavaScript("""
    (() => {
      const cuCalls = [];
      const fbuCalls = [];
      let rafQueued = [];
      let flipCount = 0;
      let scaleCount = 0;
      const origRAF = window.requestAnimationFrame;
      window.requestAnimationFrame = (cb) => { rafQueued.push(cb); return rafQueued.length; };
      try {
        let createdDisplay = null;
        window.RFB = function(target) {
          this._rfbConnectionState = 'connected';
          this._supportsContinuousUpdates = true;
          this._enabledContinuousUpdates = true;
          this._fbWidth = 1280;
          this._fbHeight = 800;
          this._sock = {};
          this._display = {
            _renderQ: [],
            _renderQPush(a) { this._renderQ.push(a); },
            _scanRenderQ() {},
            imageRect() {},
            flip() { flipCount++; }
          };
          createdDisplay = this._display;
          this._updateClip = () => {};
          this._updateScale = () => { scaleCount++; };
          this._saveExpectedClientSize = () => {};
          this.addEventListener = () => {};
          this.disconnect = () => {};
        };
        window.RFB.messages = {
          enableContinuousUpdates(_sock, enabled, x, y, w, h) { cuCalls.push({ enabled, w, h }); },
          fbUpdateRequest(_sock, inc, x, y, w, h) { fbuCalls.push({ inc, w, h }); }
        };
        window.swarmBox.connect('/desktop/session/' + 'B'.repeat(43), false);
        const refitOk = window.swarmBox.refit();
        // First flip presents immediately; three subsequent bursts coalesce into a single rAF blit.
        createdDisplay.flip();
        const afterFirst = flipCount;
        createdDisplay.flip();
        createdDisplay.flip();
        createdDisplay.flip();
        const beforeRaf = flipCount;
        const queuedCount = rafQueued.length;
        while (rafQueued.length) rafQueued.shift()();
        const afterRaf = flipCount;
        window.swarmBox.pause(true);
        window.swarmBox.pause(false);
        return { refitOk, scaleCount, afterFirst, beforeRaf, queuedCount, afterRaf, cuCalls, fbuCalls };
      } finally {
        window.requestAnimationFrame = origRAF;
      }
    })()
    """) as? [String: Any]

    #expect(result?["refitOk"] as? Bool == true)
    #expect((result?["scaleCount"] as? Int ?? 0) >= 1)
    #expect(result?["afterFirst"] as? Int == 1)
    #expect(result?["beforeRaf"] as? Int == 1)
    #expect(result?["queuedCount"] as? Int == 1)
    #expect(result?["afterRaf"] as? Int == 2)
    let cuCalls = result?["cuCalls"] as? [[String: Any]] ?? []
    #expect(cuCalls.count == 2)
    #expect(cuCalls[0]["enabled"] as? Bool == false)
    #expect(cuCalls[1]["enabled"] as? Bool == true)
    let fbuCalls = result?["fbuCalls"] as? [[String: Any]] ?? []
    #expect(fbuCalls.count == 1)
    #expect(fbuCalls[0]["inc"] as? Bool == true)
}

@MainActor @Test func viewerImageRectScansRenderQAfterCreateImageBitmapResolvesAndRejects() async throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    let listener = try #require(closedLoopbackPort())
    viewer.show(path: goodTicket, control: false, connection: URL(string: "http://127.0.0.1:\(listener)")!)
    let deadline = Date().addingTimeInterval(10)
    var ready = false
    while Date() < deadline {
        if (try? await viewer.webView.evaluateJavaScript("typeof window.swarmBox === 'object'") as? Bool) == true {
            ready = true
            break
        }
        try await Task.sleep(for: .milliseconds(50))
    }
    #expect(ready)

    // Start async test inside the page: exercise real createImageBitmap fulfillment (1x1 PNG) and rejection (corrupt bytes).
    _ = try await viewer.webView.evaluateJavaScript("""
    (() => {
      window.__bbScanTest = { done: false, error: null };
      const origRAF = window.requestAnimationFrame;
      window.requestAnimationFrame = (cb) => { cb(); return 1; };
      let createdDisplay = null;
      let scanCalls = 0;
      let flipCalls = 0;
      window.RFB = function() {
        this._rfbConnectionState = 'connected';
        this._fbWidth = 100;
        this._fbHeight = 100;
        this._sock = {};
        this._display = {
          _renderQ: [],
          _renderQPush(item) { this._renderQ.push(item); },
          _scanRenderQ() {
            scanCalls++;
            while (this._renderQ.length > 0) {
              const head = this._renderQ[0];
              if (head.type === 'frame') {
                if (!head.frame.ready) break;
                this._renderQ.shift();
              } else if (head.type === 'flip') {
                this._renderQ.shift();
                this.flip(true);
              } else {
                this._renderQ.shift();
              }
            }
          },
          imageRect() {},
          flip() { flipCalls++; }
        };
        createdDisplay = this._display;
        this._updateClip = () => {};
        this._updateScale = () => {};
        this._saveExpectedClientSize = () => {};
        this.addEventListener = () => {};
        this.disconnect = () => {};
      };
      window.RFB.messages = { enableContinuousUpdates() {}, fbUpdateRequest() {} };
      window.swarmBox.connect('/desktop/session/' + 'C'.repeat(43), false);

      // 1x1 transparent PNG
      const pngBytes = new Uint8Array([
        0x89,0x50,0x4e,0x47,0x0d,0x0a,0x1a,0x0a,0x00,0x00,0x00,0x0d,0x49,0x48,0x44,0x52,
        0x00,0x00,0x00,0x01,0x00,0x00,0x00,0x01,0x08,0x06,0x00,0x00,0x00,0x1f,0x15,0xc4,
        0x89,0x00,0x00,0x00,0x0a,0x49,0x44,0x41,0x54,0x78,0x9c,0x63,0x00,0x01,0x00,0x00,
        0x05,0x00,0x01,0x0d,0x0a,0x2d,0xb4,0x00,0x00,0x00,0x00,0x49,0x45,0x4e,0x44,0xae,
        0x42,0x60,0x82
      ]);

      (async () => {
        try {
          // 1. Valid PNG: decode resolves -> _scanRenderQ drains frame + queued flip.
          createdDisplay.imageRect(0, 0, 1, 1, 'image/png', pngBytes);
          const validFrame = createdDisplay._renderQ[0].frame;
          createdDisplay.flip();
          const scansBeforeResolve = scanCalls;
          await validFrame.promise;
          const scansAfterResolve = scanCalls;
          const flipsAfterResolve = flipCalls;
          const qLenAfterResolve = createdDisplay._renderQ.length;

          // 2. Corrupt bytes: decode rejects -> _scanRenderQ drops failed frame + drains queued flip.
          createdDisplay.imageRect(0, 0, 1, 1, 'image/png', new Uint8Array([1, 2, 3, 4]));
          const badFrame = createdDisplay._renderQ[0].frame;
          createdDisplay.flip();
          await badFrame.promise;
          const scansAfterReject = scanCalls;
          const flipsAfterReject = flipCalls;
          const qLenAfterReject = createdDisplay._renderQ.length;

          window.__bbScanTest = {
            done: true,
            scansBeforeResolve,
            scansAfterResolve,
            flipsAfterResolve,
            qLenAfterResolve,
            scansAfterReject,
            flipsAfterReject,
            qLenAfterReject
          };
        } catch (err) {
          window.__bbScanTest = { done: true, error: String(err) };
        } finally {
          window.requestAnimationFrame = origRAF;
        }
      })();
      return true;
    })()
    """)

    let testDeadline = Date().addingTimeInterval(5)
    var testResult: [String: Any]?
    while Date() < testDeadline {
        if let res = try? await viewer.webView.evaluateJavaScript("window.__bbScanTest") as? [String: Any],
           res["done"] as? Bool == true {
            testResult = res
            break
        }
        try await Task.sleep(for: .milliseconds(25))
    }

    let res = try #require(testResult)
    #expect(res["error"] == nil)
    #expect(res["scansBeforeResolve"] as? Int == 0)
    #expect(res["scansAfterResolve"] as? Int == 1)
    #expect(res["flipsAfterResolve"] as? Int == 1)
    #expect(res["qLenAfterResolve"] as? Int == 0)
    #expect(res["scansAfterReject"] as? Int == 2)
    #expect(res["flipsAfterReject"] as? Int == 2)
    #expect(res["qLenAfterReject"] as? Int == 0)
}

@MainActor @Test func expandAndCollapseKeepBrowserBoxModelAttachedAndDoubleClickIntact() throws {
    _ = NSApplication.shared
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: "srv-1", name: "Studio", kind: .local, address: "")
    let botID = UUID()
    let model = store.browserBoxSession(bot: botID, server: server)

    func doubleClick() throws -> NSEvent {
        try #require(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: NSPoint(x: 40, y: 40),
            modifierFlags: [],
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            eventNumber: 0,
            clickCount: 2,
            pressure: 1
        ))
    }

    model.viewer.received(["event": "ready"])
    model.viewer.received(["event": "connect", "control": false])

    // Inspector mounts and attaches.
    model.attach()
    #expect(model.attached == 1)
    #expect(!model.hidden)
    #expect(!model.viewer.paused)
    #expect(model.viewer.onCanvasDoubleClick != nil)

    // Double-click in watching mode expands.
    #expect(model.viewer.handleCanvasMouseDown(try doubleClick()))
    #expect(store.expandedBrowserBox?.bot == botID)

    // Expanded overlay mounts and attaches; collapsing via double-click & unmounting overlay keeps inspector attached.
    model.attach()
    #expect(model.attached == 2)
    #expect(model.viewer.handleCanvasMouseDown(try doubleClick()))
    #expect(store.expandedBrowserBox == nil)

    model.detach()
    #expect(model.attached == 1)
    #expect(!model.hidden)
    #expect(model.hiddenSince == nil)
    #expect(!model.viewer.paused)
    #expect(model.viewer.onCanvasDoubleClick != nil)

    // Inspector double-click still expands cleanly after overlay collapse.
    #expect(model.viewer.handleCanvasMouseDown(try doubleClick()))
    #expect(store.expandedBrowserBox?.bot == botID)
    store.collapseBrowserBox()

    // Floating window disables canvas double-click; closing it restores it.
    model.setInWindow(true)
    #expect(model.viewer.onCanvasDoubleClick == nil)
    #expect(!model.viewer.handleCanvasMouseDown(try doubleClick()))
    model.setInWindow(false)
    #expect(model.viewer.onCanvasDoubleClick != nil)

    // Inspector unmounts -> fully detached and paused.
    model.detach()
    #expect(model.attached == 0)
    #expect(model.hidden)
    #expect(model.viewer.paused)
}
