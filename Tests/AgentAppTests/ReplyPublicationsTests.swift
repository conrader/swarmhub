import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// A sample session with a task passed on by SwarmHub, four published files,
/// the reply that links them by their paths on the server, and a later reply.
private let sessionRows: [HerdrClient.Item] = [
    .init(id: 100, kind: "reply", text: "Previous task complete."),
    .init(id: 101, kind: "task", text: "[Answer from the bot Helper, passed on by SwarmHub] Approved.", state: "sent"),
    .init(id: 103, kind: "artifact", text: "", state: "saved", detail: "overview.png"),
    .init(id: 104, kind: "artifact", text: "", state: "saved", detail: "details.png"),
    .init(id: 105, kind: "artifact", text: "", state: "saved", detail: "mobile.png"),
    .init(id: 106, kind: "artifact", text: "", state: "saved", detail: "report-preview.html"),
    .init(id: 108, kind: "reply", text: sampleReply, state: "received"),
    .init(id: 110, kind: "reply", text: "Done.", state: "received"),
]

private let sampleRoot = "file:///srv/swarmhub-agents/00000000-0000-0000-0000-000000000001/sample-app/"
private let sampleReply = """
**Sample files**
- [overview.png](\(sampleRoot)overview.png) — overview.
- [details.png](\(sampleRoot)details.png) — details.
- [mobile.png](\(sampleRoot)mobile.png) — mobile view.
- [report-preview.html](\(sampleRoot)report-preview.html) — interactive preview.
"""

private func sessionJSON() -> [[String: Any]] {
    sessionRows.map { row in
        var json: [String: Any] = ["id": row.id, "kind": row.kind, "text": row.text]
        if let detail = row.detail { json["detail"] = detail }
        if let state = row.state { json["state"] = state }
        return json
    }
}

@Test func aReplyGetsTheFilesItsTurnPublishedAndNoOtherTurns() throws {
    let files = try #require(HerdrReplyResults.files(forReply: 108, in: sessionRows, reachesStart: false))
    #expect(files.map(\.id) == [103, 104, 105, 106])
    #expect(files.map(\.title) == ["overview.png", "details.png", "mobile.png", "report-preview.html"])
    #expect(files.allSatisfy { $0.kind == .file })
    #expect(HerdrReplyResults.files(forReply: 110, in: sessionRows, reachesStart: false) == [], "a later reply does not take the earlier reply's files")
    #expect(HerdrReplyResults.files(forReply: 9999, in: sessionRows, reachesStart: true) == nil, "another session saved this reply")
    #expect(HerdrReplyResults.files(forReply: 103, in: sessionRows, reachesStart: true) == nil, "only a reply has files")

    // A page that starts after an unseen task cannot say which turn its files belong to, unless it is the session's first page.
    let partial = Array(sessionRows.drop { $0.id < 103 })
    #expect(HerdrReplyResults.files(forReply: 108, in: partial, reachesStart: false) == nil)
    #expect(HerdrReplyResults.files(forReply: 108, in: partial, reachesStart: true)?.count == 4)

    // A Library page and a memory suggestion have their own cards.
    var withOthers = sessionRows
    var page = HerdrClient.Item(id: 107, kind: "page", text: "", detail: "Plan")
    page.pageId = 4
    withOthers.append(page)
    withOthers.append(.init(id: 102, kind: "reply", text: "", memoryProposal: "pending"))
    #expect(HerdrReplyResults.files(forReply: 108, in: withOthers, reachesStart: false)?.map(\.id) == [103, 104, 105, 106])
}

@Test func aServerPathLinkResolvesToThePublicationWithItsName() throws {
    let results = HerdrReplyResults(serverID: "fixture", items: try #require(HerdrReplyResults.files(forReply: 108, in: sessionRows, reachesStart: false)))
    func link(_ text: String) -> Int? { URL(string: text).flatMap(results.publication(forLink:))?.id }
    #expect(link(sampleRoot + "overview.png") == 103)
    #expect(link(sampleRoot + "report-preview.html") == 106, "a page that is not media still resolves")
    #expect(link("/srv/elsewhere/mobile.png") == 105, "a bare absolute path is a link on the bot's machine too")
    #expect(link("file://localhost/srv/x/details.png") == 104)
    #expect(link("file://fixture/srv/x/overview.png") == nil, "another host is not the bot's own path")
    #expect(link("https://example.com/overview.png") == nil)
    #expect(link(sampleRoot + "not-published.png") == nil)
    #expect(link(sampleRoot) == nil, "a folder is not a file")

    var twice = results
    twice.items.append(try #require(HerdrPublishedResult(.init(id: 111, kind: "artifact", text: "", detail: "overview.png"))))
    twice.items.append(HerdrPublishedResult(memoryJournalID: 112))
    #expect(URL(string: sampleRoot + "overview.png").flatMap(twice.publication(forLink:))?.id == 111, "the newest copy of a republished name wins")
    #expect(twice.files.count == 5)
}

@Test func replyLinksToAnyLocalFileAreFoundWhileMediaLinksStayMediaOnly() throws {
    let reply = ChatMessage(role: .assistant, content: sampleReply + "\nSee https://example.com/a.png and `[code](/tmp/no.html)`.")
    #expect(reply.localFileLinks.map(\.url.lastPathComponent) == ["overview.png", "details.png", "mobile.png", "report-preview.html"])
    #expect(reply.localFileLinks.first?.title == "overview.png")
    #expect(ChatMessage(role: .user, content: sampleReply).localFileLinks.isEmpty)
    #expect(ChatMessage(role: .assistant, content: "No links here.").localFileLinks.isEmpty)

    let html = try #require(URL(string: sampleRoot + "report-preview.html"))
    #expect(ReplyMediaLink.localFileURL(html)?.path == "/srv/swarmhub-agents/00000000-0000-0000-0000-000000000001/sample-app/report-preview.html")
    #expect(ReplyMediaLink.fileURL(html) == nil, "an HTML page is not shown as inline media")
    #expect(ReplyMediaLink.fileURL(try #require(URL(string: sampleRoot + "overview.png"))) != nil)
}

@Test func publishedFileKindsDecideImagesVideosAndOtherFiles() {
    #expect(ChatMediaKind(filename: "overview.png") == .image)
    #expect(ChatMediaKind(filename: "shot.JPG") == .image)
    #expect(ChatMediaKind(filename: "demo.mp4") == .video)
    #expect(ChatMediaKind(filename: "demo.mov") == .video)
    #expect(ChatMediaKind(filename: "report-preview.html") == nil)
    #expect(ChatMediaKind(filename: "report.pdf") == nil)

    let reply = ChatMessage(role: .assistant, content: sampleReply)
    reply.publishedResults = HerdrReplyResults(serverID: "fixture", items: HerdrReplyResults.files(forReply: 108, in: sessionRows, reachesStart: false) ?? [])
    let media = MediaExtractor.items(in: [reply])
    #expect(media.filter { $0.attachment == nil && $0.url == nil }.map(\.kind) == [.image, .image, .image, .file], "each publication once, the links are not counted again")
}

@Test func onlyDocumentsAndMediaOpenInAnotherApp() throws {
    for name in ["report-preview.html", "report.pdf", "overview.png", "demo.mp4", "notes.txt", "data.csv", "data.json"] {
        #expect(PublishedFileOpening.canOpenExternally(filename: name), "\(name)")
    }
    for name in ["install.sh", "run.command", "Tool.app", "setup.pkg", "image.dmg", "bundle.zip", "script.py", "macro.scpt", "noextension", "binary.exe"] {
        #expect(!PublishedFileOpening.canOpenExternally(filename: name), "\(name)")
    }

    let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
    defer { try? FileManager.default.removeItem(at: root) }
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    let preview = root.appending(path: "report-preview.html")
    try Data("<p>v1</p>".utf8).write(to: preview)
    let kept = try PublishedFileOpening.keptCopy(of: preview, journalID: 106, in: root.appending(path: "opened"))
    try FileManager.default.removeItem(at: preview)
    #expect(try String(contentsOf: kept, encoding: .utf8) == "<p>v1</p>", "the opened copy outlives the preview's temporary file")
    #expect(kept.lastPathComponent == "report-preview.html" && kept.deletingLastPathComponent().lastPathComponent == "106")
    // Marked as downloaded, so macOS checks it when another app opens it.
    let quarantine = try kept.resourceValues(forKeys: [.quarantinePropertiesKey]).quarantineProperties
    #expect(quarantine?["LSQuarantineType"] as? String == "LSQuarantineTypeWebDownload" && quarantine?["LSQuarantineAgentName"] as? String == "SwarmHub")
    try Data("<p>v2</p>".utf8).write(to: preview)
    #expect(try String(contentsOf: try PublishedFileOpening.keptCopy(of: preview, journalID: 106, in: root.appending(path: "opened")), encoding: .utf8) == "<p>v2</p>")
}

@Test func aSavedReplyNamesItsJournalRow() {
    let row = ChatMessage(role: .assistant, content: "x", metadata: ["herdrJournal": "fixture:108 fixture:109"])
    #expect(HerdrJournalReceipt(row) == HerdrJournalReceipt(ChatMessage(role: .assistant, content: "y", metadata: ["herdrJournal": "fixture:108"])))
    #expect(HerdrJournalReceipt(row)?.serverID == "fixture" && HerdrJournalReceipt(row)?.id == 108)
    #expect(HerdrJournalReceipt(ChatMessage(role: .assistant, content: "x")) == nil)
    #expect(HerdrJournalReceipt(ChatMessage(role: .assistant, content: "x", metadata: ["herdrJournal": ":108"])) == nil)
    #expect(HerdrJournalReceipt(ChatMessage(role: .assistant, content: "x", metadata: ["herdrJournal": "fixture:abc"])) == nil)
}

/// Opening a team history reply reads the sample bot’s session, attaches its four files and shows the images inline.
@MainActor @Test func aTeamHistoryReplyShowsTheFilesItsTurnPublished() async throws {
    let bot = Bot(name: "Sample", backend: .herdr)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    let renderer = ImageRenderer(content: Text("Sample Report").font(.title.bold()).foregroundStyle(.black).frame(width: 240, height: 180).background(.white))
    let png = try #require(renderer.cgImage.flatMap { NSBitmapImageRep(cgImage: $0).representation(using: .png, properties: [:]) })
    let http = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            let old: [String: Any] = ["name": name, "address": "t1a", "created_ms": 5, "state": "done", "template": "agy"]
            let live: [String: Any] = ["name": name, "address": "t2b", "created_ms": 7, "state": "live", "template": "agy"]
            return (200, ["core": "c", "agents": [old, live], "templates": []])
        case "/api/history/c/t2b/7": return (200, ["items": sessionJSON()])
        case "/api/library/files/103/download", "/api/library/files/104/download", "/api/library/files/105/download": return (200, png)
        default: return (404, ["error": "Unknown fixture route"])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: "fixture", name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    let reply = ChatMessage(role: .assistant, content: sampleReply, metadata: ["herdrTeamEntry": "fixture:10", "herdrJournal": "fixture:108"])
    bot.messages = [reply]
    #expect(store.herdrServer(for: bot).id == server.id)

    _ = NSApplication.shared
    let size = NSSize(width: 700, height: 1400)
    let host = NSHostingView(rootView: MessageView(message: reply, actionTarget: .bot(botID: bot.id))
        .environmentObject(store).frame(width: size.width, height: size.height))
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    defer { window.contentView = nil; window.close() }

    try await waitUntil { reply.publishedResults?.items.count == 4 }
    #expect(reply.publishedResults?.serverID == "fixture")
    #expect(reply.publishedResults?.items.map(\.id) == [103, 104, 105, 106])
    #expect(URL(string: sampleRoot + "report-preview.html").flatMap { reply.publishedResults?.publication(forLink: $0) }?.id == 106)
    try await waitUntil {
        host.layoutSubtreeIfNeeded()
        let downloads = MockHTTPProtocol.recorded(http.host).filter {
            $0.httpMethod == "GET" && $0.url?.path.hasSuffix("/download") == true
        }
        return downloads.compactMap { $0.url?.path }.sorted() == [103, 104, 105].map { "/api/library/files/\($0)/download" }
    }
    let shown = try await mountedText(host)
    #expect(shown.contains("Sample Report"), "the published screenshots render inline")
    #expect(!MockHTTPProtocol.recorded(http.host).contains { $0.url?.path == "/api/history/c/t1a/5" }, "the live session held the reply")

    // A second look in the same run does not ask the workspace again.
    let asked = MockHTTPProtocol.recorded(http.host).count
    reply.publishedResults = nil
    await store.attachJournalPublications(to: reply, in: bot)
    #expect(reply.publishedResults == nil && MockHTTPProtocol.recorded(http.host).count == asked)
}

@MainActor @Test func aReplyFromAnotherServerOrWithoutItsRowsGetsNoFiles() async throws {
    let bot = Bot(name: "Sample", backend: .herdr)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    let http = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            return (200, ["core": "c", "agents": [["name": name, "address": "t2b", "created_ms": 7, "state": "live", "template": "agy"]], "templates": []])
        case "/api/history/c/t2b/7": return (200, ["items": [["id": 201, "kind": "task", "text": "New task"], ["id": 202, "kind": "reply", "text": "New reply"]]])
        default: return (404, ["error": "Unknown fixture route"])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: "fixture", name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    let elsewhere = ChatMessage(role: .assistant, content: sampleReply, metadata: ["herdrJournal": "other:108"])
    let restarted = ChatMessage(role: .assistant, content: sampleReply, metadata: ["herdrJournal": "fixture:108"])
    bot.messages = [elsewhere, restarted]
    await store.attachJournalPublications(to: elsewhere, in: bot)
    #expect(MockHTTPProtocol.recorded(http.host).isEmpty, "a reply another server saved is not looked up here")
    await store.attachJournalPublications(to: restarted, in: bot)
    #expect(restarted.publishedResults == nil, "the session now holds only newer rows")
}
