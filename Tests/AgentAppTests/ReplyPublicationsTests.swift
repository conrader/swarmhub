import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// The rows S24's session saved around its reply 3930 on dmt: a task passed on by SwarmHub, four published files,
/// the reply that links them by their paths on the server, and a later reply.
private let sessionRows: [HerdrClient.Item] = [
    .init(id: 3885, kind: "reply", text: "Parked #900."),
    .init(id: 3889, kind: "task", text: "[Answer from the bot Jarvis, passed on by SwarmHub] ZGODA", state: "sent"),
    .init(id: 3925, kind: "artifact", text: "", state: "saved", detail: "desktop-main.png"),
    .init(id: 3926, kind: "artifact", text: "", state: "saved", detail: "desktop-4-shareholders.png"),
    .init(id: 3927, kind: "artifact", text: "", state: "saved", detail: "mobile-artifact.png"),
    .init(id: 3928, kind: "artifact", text: "", state: "saved", detail: "chat-umowa-impeccable.html"),
    .init(id: 3930, kind: "reply", text: s24Reply, state: "received"),
    .init(id: 3934, kind: "reply", text: "Gotowe.", state: "received"),
]

private let s24Root = "file:///root/swarmhub-agents/dd66d38e-44d3-4631-aa5f-cffdc2218a2f/s24-company-chatbot/preview/"
private let s24Reply = """
**Opublikowane materiały**
- [desktop-main.png](\(s24Root)desktop-main.png) — widok główny.
- [desktop-4-shareholders.png](\(s24Root)desktop-4-shareholders.png) — 4. wspólnik.
- [mobile-artifact.png](\(s24Root)mobile-artifact.png) — widok mobilny.
- [chat-umowa-impeccable.html](\(s24Root)chat-umowa-impeccable.html) — interaktywny prototyp.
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
    let files = try #require(HerdrReplyResults.files(forReply: 3930, in: sessionRows, reachesStart: false))
    #expect(files.map(\.id) == [3925, 3926, 3927, 3928])
    #expect(files.map(\.title) == ["desktop-main.png", "desktop-4-shareholders.png", "mobile-artifact.png", "chat-umowa-impeccable.html"])
    #expect(files.allSatisfy { $0.kind == .file })
    #expect(HerdrReplyResults.files(forReply: 3934, in: sessionRows, reachesStart: false) == [], "a later reply does not take the earlier reply's files")
    #expect(HerdrReplyResults.files(forReply: 9999, in: sessionRows, reachesStart: true) == nil, "another session saved this reply")
    #expect(HerdrReplyResults.files(forReply: 3925, in: sessionRows, reachesStart: true) == nil, "only a reply has files")

    // A page that starts after an unseen task cannot say which turn its files belong to, unless it is the session's first page.
    let partial = Array(sessionRows.drop { $0.id < 3925 })
    #expect(HerdrReplyResults.files(forReply: 3930, in: partial, reachesStart: false) == nil)
    #expect(HerdrReplyResults.files(forReply: 3930, in: partial, reachesStart: true)?.count == 4)

    // A Library page and a memory suggestion have their own cards.
    var withOthers = sessionRows
    var page = HerdrClient.Item(id: 3929, kind: "page", text: "", detail: "Plan")
    page.pageId = 4
    withOthers.append(page)
    withOthers.append(.init(id: 3924, kind: "reply", text: "", memoryProposal: "pending"))
    #expect(HerdrReplyResults.files(forReply: 3930, in: withOthers, reachesStart: false)?.map(\.id) == [3925, 3926, 3927, 3928])
}

@Test func aServerPathLinkResolvesToThePublicationWithItsName() throws {
    let results = HerdrReplyResults(serverID: "dmt", items: try #require(HerdrReplyResults.files(forReply: 3930, in: sessionRows, reachesStart: false)))
    func link(_ text: String) -> Int? { URL(string: text).flatMap(results.publication(forLink:))?.id }
    #expect(link(s24Root + "desktop-main.png") == 3925)
    #expect(link(s24Root + "chat-umowa-impeccable.html") == 3928, "a page that is not media still resolves")
    #expect(link("/root/elsewhere/mobile-artifact.png") == 3927, "a bare absolute path is a link on the bot's machine too")
    #expect(link("file://localhost/root/x/desktop-4-shareholders.png") == 3926)
    #expect(link("file://dmt/root/x/desktop-main.png") == nil, "another host is not the bot's own path")
    #expect(link("https://example.com/desktop-main.png") == nil)
    #expect(link(s24Root + "not-published.png") == nil)
    #expect(link(s24Root) == nil, "a folder is not a file")

    var twice = results
    twice.items.append(try #require(HerdrPublishedResult(.init(id: 3940, kind: "artifact", text: "", detail: "desktop-main.png"))))
    twice.items.append(HerdrPublishedResult(memoryJournalID: 3941))
    #expect(URL(string: s24Root + "desktop-main.png").flatMap(twice.publication(forLink:))?.id == 3940, "the newest copy of a republished name wins")
    #expect(twice.files.count == 5)
}

@Test func replyLinksToAnyLocalFileAreFoundWhileMediaLinksStayMediaOnly() throws {
    let reply = ChatMessage(role: .assistant, content: s24Reply + "\nSee https://example.com/a.png and `[code](/tmp/no.html)`.")
    #expect(reply.localFileLinks.map(\.url.lastPathComponent) == ["desktop-main.png", "desktop-4-shareholders.png", "mobile-artifact.png", "chat-umowa-impeccable.html"])
    #expect(reply.localFileLinks.first?.title == "desktop-main.png")
    #expect(ChatMessage(role: .user, content: s24Reply).localFileLinks.isEmpty)
    #expect(ChatMessage(role: .assistant, content: "No links here.").localFileLinks.isEmpty)

    let html = try #require(URL(string: s24Root + "chat-umowa-impeccable.html"))
    #expect(ReplyMediaLink.localFileURL(html)?.path == "/root/swarmhub-agents/dd66d38e-44d3-4631-aa5f-cffdc2218a2f/s24-company-chatbot/preview/chat-umowa-impeccable.html")
    #expect(ReplyMediaLink.fileURL(html) == nil, "an HTML page is not shown as inline media")
    #expect(ReplyMediaLink.fileURL(try #require(URL(string: s24Root + "desktop-main.png"))) != nil)
}

@Test func publishedFileKindsDecideImagesVideosAndOtherFiles() {
    #expect(ChatMediaKind(filename: "desktop-main.png") == .image)
    #expect(ChatMediaKind(filename: "shot.JPG") == .image)
    #expect(ChatMediaKind(filename: "demo.mp4") == .video)
    #expect(ChatMediaKind(filename: "demo.mov") == .video)
    #expect(ChatMediaKind(filename: "chat-umowa-impeccable.html") == nil)
    #expect(ChatMediaKind(filename: "umowa.pdf") == nil)

    let reply = ChatMessage(role: .assistant, content: s24Reply)
    reply.publishedResults = HerdrReplyResults(serverID: "dmt", items: HerdrReplyResults.files(forReply: 3930, in: sessionRows, reachesStart: false) ?? [])
    let media = MediaExtractor.items(in: [reply])
    #expect(media.filter { $0.attachment == nil && $0.url == nil }.map(\.kind) == [.image, .image, .image, .file], "each publication once, the links are not counted again")
}

@Test func onlyDocumentsAndMediaOpenInAnotherApp() throws {
    for name in ["chat-umowa-impeccable.html", "umowa.pdf", "desktop-main.png", "demo.mp4", "notes.txt", "data.csv", "data.json"] {
        #expect(PublishedFileOpening.canOpenExternally(filename: name), "\(name)")
    }
    for name in ["install.sh", "run.command", "Tool.app", "setup.pkg", "image.dmg", "bundle.zip", "script.py", "macro.scpt", "noextension", "binary.exe"] {
        #expect(!PublishedFileOpening.canOpenExternally(filename: name), "\(name)")
    }

    let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
    defer { try? FileManager.default.removeItem(at: root) }
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    let preview = root.appending(path: "chat-umowa-impeccable.html")
    try Data("<p>v1</p>".utf8).write(to: preview)
    let kept = try PublishedFileOpening.keptCopy(of: preview, journalID: 3928, in: root.appending(path: "opened"))
    try FileManager.default.removeItem(at: preview)
    #expect(try String(contentsOf: kept, encoding: .utf8) == "<p>v1</p>", "the opened copy outlives the preview's temporary file")
    #expect(kept.lastPathComponent == "chat-umowa-impeccable.html" && kept.deletingLastPathComponent().lastPathComponent == "3928")
    // Marked as downloaded, so macOS checks it when another app opens it.
    let quarantine = try kept.resourceValues(forKeys: [.quarantinePropertiesKey]).quarantineProperties
    #expect(quarantine?["LSQuarantineType"] as? String == "LSQuarantineTypeWebDownload" && quarantine?["LSQuarantineAgentName"] as? String == "SwarmHub")
    try Data("<p>v2</p>".utf8).write(to: preview)
    #expect(try String(contentsOf: try PublishedFileOpening.keptCopy(of: preview, journalID: 3928, in: root.appending(path: "opened")), encoding: .utf8) == "<p>v2</p>")
}

@Test func aSavedReplyNamesItsJournalRow() {
    let row = ChatMessage(role: .assistant, content: "x", metadata: ["herdrJournal": "dmt:3930 dmt:3931"])
    #expect(HerdrJournalReceipt(row) == HerdrJournalReceipt(ChatMessage(role: .assistant, content: "y", metadata: ["herdrJournal": "dmt:3930"])))
    #expect(HerdrJournalReceipt(row)?.serverID == "dmt" && HerdrJournalReceipt(row)?.id == 3930)
    #expect(HerdrJournalReceipt(ChatMessage(role: .assistant, content: "x")) == nil)
    #expect(HerdrJournalReceipt(ChatMessage(role: .assistant, content: "x", metadata: ["herdrJournal": ":3930"])) == nil)
    #expect(HerdrJournalReceipt(ChatMessage(role: .assistant, content: "x", metadata: ["herdrJournal": "dmt:abc"])) == nil)
}

/// The reply S24 sent after Jarvis's approval came from the team history with no file cards: opening the chat
/// reads S24's session, attaches the four files and shows the images inline.
@MainActor @Test func aTeamHistoryReplyShowsTheFilesItsTurnPublished() async throws {
    let bot = Bot(name: "S24", backend: .herdr)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    let renderer = ImageRenderer(content: Text("Vistula Robotics").font(.title.bold()).foregroundStyle(.black).padding().background(.white))
    let png = try #require(renderer.cgImage.flatMap { NSBitmapImageRep(cgImage: $0).representation(using: .png, properties: [:]) })
    let http = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            let old: [String: Any] = ["name": name, "address": "t10a", "created_ms": 5, "state": "done", "template": "agy"]
            let live: [String: Any] = ["name": name, "address": "t16d", "created_ms": 7, "state": "live", "template": "agy"]
            return (200, ["core": "c", "agents": [old, live], "templates": []])
        case "/api/history/c/t16d/7": return (200, ["items": sessionJSON()])
        case "/api/library/files/3925/download", "/api/library/files/3926/download", "/api/library/files/3927/download": return (200, png)
        default: return (404, ["error": "Unknown fixture route"])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: "dmt", name: "DMT", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    let reply = ChatMessage(role: .assistant, content: s24Reply, metadata: ["herdrTeamEntry": "dmt:2739", "herdrJournal": "dmt:3930"])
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
    #expect(reply.publishedResults?.serverID == "dmt")
    #expect(reply.publishedResults?.items.map(\.id) == [3925, 3926, 3927, 3928])
    #expect(URL(string: s24Root + "chat-umowa-impeccable.html").flatMap { reply.publishedResults?.publication(forLink: $0) }?.id == 3928)
    try await waitUntil {
        host.layoutSubtreeIfNeeded()
        return MockHTTPProtocol.recorded(http.host).filter { $0.url?.path.hasSuffix("/download") == true }.count == 3
    }
    let shown = try await mountedText(host)
    #expect(shown.contains("Vistula Robotics"), "the published screenshots render inline")
    #expect(!MockHTTPProtocol.recorded(http.host).contains { $0.url?.path == "/api/history/c/t10a/5" }, "the live session held the reply")

    // A second look in the same run does not ask the workspace again.
    let asked = MockHTTPProtocol.recorded(http.host).count
    reply.publishedResults = nil
    await store.attachJournalPublications(to: reply, in: bot)
    #expect(reply.publishedResults == nil && MockHTTPProtocol.recorded(http.host).count == asked)
}

@MainActor @Test func aReplyFromAnotherServerOrWithoutItsRowsGetsNoFiles() async throws {
    let bot = Bot(name: "S24", backend: .herdr)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    let http = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            return (200, ["core": "c", "agents": [["name": name, "address": "t16d", "created_ms": 7, "state": "live", "template": "agy"]], "templates": []])
        case "/api/history/c/t16d/7": return (200, ["items": [["id": 4001, "kind": "task", "text": "New task"], ["id": 4002, "kind": "reply", "text": "New reply"]]])
        default: return (404, ["error": "Unknown fixture route"])
        }
    }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: "dmt", name: "DMT", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    let elsewhere = ChatMessage(role: .assistant, content: s24Reply, metadata: ["herdrJournal": "mini:3930"])
    let restarted = ChatMessage(role: .assistant, content: s24Reply, metadata: ["herdrJournal": "dmt:3930"])
    bot.messages = [elsewhere, restarted]
    await store.attachJournalPublications(to: elsewhere, in: bot)
    #expect(MockHTTPProtocol.recorded(http.host).isEmpty, "a reply another server saved is not looked up here")
    await store.attachJournalPublications(to: restarted, in: bot)
    #expect(restarted.publishedResults == nil, "the session now holds only newer rows")
}
