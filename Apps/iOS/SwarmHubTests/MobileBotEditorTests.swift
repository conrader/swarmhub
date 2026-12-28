import Foundation
import SwarmHubCore
import Testing
@testable import SwarmHub

/// A workspace as far as the bot editor needs one: it answers per host and records what it was sent.
private final class BotEditorServer: URLProtocol, @unchecked Sendable {
    struct Sent: Sendable {
        let method: String
        let path: String
        let body: Data?

        var line: String { "\(method) \(path)" }
        func object() throws -> [String: Any] {
            let data = try #require(body)
            return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        }
    }
    /// Answers a request; `count` is how many like it (method and path) came before.
    typealias Handler = @Sendable (_ request: Sent, _ count: Int) -> (Int, String)

    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: Handler] = [:]
    nonisolated(unsafe) private static var log: [String: [Sent]] = [:]

    static func api(_ name: String, handler: @escaping Handler) -> WorkspaceAPI {
        let host = "\(name)-\(UUID().uuidString.lowercased()).test"
        lock.withLock { handlers[host] = handler; log[host] = [] }
        let session = URLSession(configuration: WorkspaceAPI.makeSessionConfiguration(protocolClasses: [BotEditorServer.self]))
        return WorkspaceAPI(base: URL(string: "https://\(host)")!, token: "test-token", session: session)
    }

    static func sent(to api: WorkspaceAPI) -> [Sent] { lock.withLock { log[api.base.host() ?? ""] ?? [] } }

    override class func canInit(with request: URLRequest) -> Bool {
        lock.withLock { handlers[request.url?.host() ?? ""] != nil }
    }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url, let host = url.host() else { return }
        let sent = Sent(method: request.httpMethod ?? "GET", path: url.path, body: Self.body(of: request))
        let (handler, count) = Self.lock.withLock {
            let before = Self.log[host, default: []].count { $0.line == sent.line }
            Self.log[host, default: []].append(sent)
            return (Self.handlers[host], before)
        }
        let (status, text) = handler?(sent, count) ?? (500, "{}")
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(text.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    private static func body(of request: URLRequest) -> Data? {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var data = Data(), buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count <= 0 { break }
            data.append(buffer, count: count)
        }
        return data
    }
}

private let fox = "a79b16c2-0000-4000-8000-000000000001", owl = "801d2dcf-0000-4000-8000-000000000002"

private func botJSON(_ id: String, _ name: String, revision: Int? = nil) -> String {
    let tail = revision.map { ",\"revision\":\($0)" } ?? ""
    return """
    {"id":"\(id)","name":"\(name)","agent_name":"\(name.lowercased())-\(id.prefix(6))","main":false,"template":"","model":"","instructions":""\(tail)}
    """
}

private func makeBot(_ id: String, _ name: String, revision: Int64? = nil) -> Bot {
    Bot(id: id, name: name, agentName: "\(name.lowercased())-\(id.prefix(6))", main: false, template: "", model: "", instructions: "", revision: revision)
}

/// A layout with fields no app of today knows, at every level the phone's change passes through.
private let storedLayout = """
{"pinned":["\(owl)"],"sections":[{"id":"6C1F","name":"Infra","collapsed":true,"bots":["\(owl)"],"icon":"bolt"}],
 "unsectioned_collapsed":false,"from_a_later_mac":{"kept":[1,2.5,null,"x"]},
 "bots":{"\(owl)":{"avatar_name":"faceSky","avatar_mark":null,"colour":"#112233","glow":7},
         "\(fox)":{"avatar_name":"faceCoral","avatar_mark":{"shape":"blob","colour":"green","tilt":3},"colour":null,"avatar_seed":"seed-1","hat":"red"}}}
"""

private func json(_ text: String) throws -> NSDictionary {
    try #require(try JSONSerialization.jsonObject(with: Data(text.utf8)) as? NSDictionary)
}

@MainActor private func makeStore(_ api: WorkspaceAPI, bots: [Bot] = []) -> MobileStore {
    let directory = FileManager.default.temporaryDirectory.appending(path: "bot-editor-\(UUID().uuidString)")
    let store = MobileStore(defaults: UserDefaults(suiteName: "bot-editor.\(UUID().uuidString)")!, api: api, journalDirectory: directory)
    store.bots = bots
    return store
}

@Suite("Bot editor: the shared layout")
struct BotEditorLayoutTests {
    @Test func anAvatarChangesOnlyItsOwnWordsInTheStoredJSON() throws {
        let answer = Data(#"{"revision":7,"layout":\#(storedLayout)}"#.utf8)
        let body = try PhoneLayoutEdit.body(from: answer, bot: fox.uppercased(), mark: AvatarMark(shape: "star", colour: "blue"))
        let sent = try #require(try JSONSerialization.jsonObject(with: body) as? NSDictionary)
        #expect(sent["base_revision"] as? Int == 7)
        #expect(Set(sent.allKeys.compactMap { $0 as? String }) == ["base_revision", "layout"])

        let expected = storedLayout.replacingOccurrences(of: #""shape":"blob","colour":"green""#, with: #""shape":"star","colour":"blue""#)
        #expect(expected != storedLayout)
        let kept = try json(expected)
        #expect(sent["layout"] as? NSDictionary == kept, "pins, sections and every unknown field go back as they came")
    }

    @Test func aNewBotIsAddedAndAnEmptyLayoutIsStarted() throws {
        let mark = AvatarMark(shape: "cat", colour: "red")
        let added = try #require(try JSONSerialization.jsonObject(with: PhoneLayoutEdit.body(
            from: Data(#"{"revision":7,"layout":\#(storedLayout)}"#.utf8), bot: "NEW-1", mark: mark)) as? [String: Any])
        let bots = try #require((added["layout"] as? [String: Any])?["bots"] as? [String: Any])
        #expect(Set(bots.keys) == [fox, owl, "new-1"])

        let started = try #require(try JSONSerialization.jsonObject(with: PhoneLayoutEdit.body(
            from: Data(#"{"revision":0,"layout":null}"#.utf8), bot: "new-1", mark: mark)) as? NSDictionary)
        let expected = try json(#"{"base_revision":0,"layout":{"bots":{"new-1":{"avatar_mark":{"shape":"cat","colour":"red"}}}}}"#)
        #expect(started == expected)
    }

    @Test func aLayoutThatIsNotOneIsNeverWrittenOver() {
        let mark = AvatarMark(shape: "cat", colour: "red")
        for answer in ["{}", "[]", #"{"revision":1,"layout":"x"}"#, #"{"revision":1,"layout":{"bots":[]}}"#] {
            #expect(throws: WorkspaceAPI.Failure.undecodable) { try PhoneLayoutEdit.body(from: Data(answer.utf8), bot: "a", mark: mark) }
        }
    }

    @Test func aWriteRefusedForANewerCopyIsMadeAgainOnThatCopy() async throws {
        // Between the phone's read and its write a Mac pinned the fox: revision 8.
        let newer = storedLayout.replacingOccurrences(of: #""pinned":["\#(owl)"]"#, with: #""pinned":["\#(owl)","\#(fox)"]"#)
        let api = BotEditorServer.api("conflict") { sent, count in
            switch (sent.line, count) {
            case ("GET /api/app/layout", 0): return (200, #"{"revision":7,"layout":\#(storedLayout)}"#)
            case ("GET /api/app/layout", _): return (200, #"{"revision":8,"layout":\#(newer)}"#)
            case ("PUT /api/app/layout", 0): return (409, #"{"error":"changed","kind":"revision_conflict","revision":8,"layout":\#(newer)}"#)
            case ("PUT /api/app/layout", _): return (200, #"{"revision":9,"layout":\#(newer)}"#)
            default: return (404, "{}")
            }
        }
        let layout = try await api.setAvatar(AvatarMark(shape: "star", colour: "blue"), bot: fox)
        #expect(layout?.pinned == [owl, fox])

        let sent = BotEditorServer.sent(to: api)
        #expect(sent.map(\.method) == ["GET", "PUT", "GET", "PUT"])
        let first = try sent[1].object(), second = try sent[3].object()
        #expect(first["base_revision"] as? Int == 7 && second["base_revision"] as? Int == 8)
        let expected = newer.replacingOccurrences(of: #""shape":"blob","colour":"green""#, with: #""shape":"star","colour":"blue""#)
        let merged = try json(expected)
        #expect(second["layout"] as? NSDictionary == merged, "the Mac's pin and the phone's avatar are both kept")
    }

    @Test func aLayoutThatKeepsChangingIsGivenUpAndAnOldServerIsNotWrittenTo() async throws {
        let busy = BotEditorServer.api("busy") { sent, _ in
            sent.method == "GET" ? (200, #"{"revision":7,"layout":null}"#) : (409, #"{"error":"changed","revision":8,"layout":null}"#)
        }
        await #expect(throws: WorkspaceAPI.Failure.self) { try await busy.setAvatar(AvatarMark(shape: "star", colour: "blue"), bot: fox) }
        #expect(BotEditorServer.sent(to: busy).count { $0.method == "PUT" } == PhoneLayoutEdit.attempts)

        let old = BotEditorServer.api("old") { _, _ in (404, "") }
        await #expect(throws: WorkspaceAPI.Failure.self) { try await old.setAvatar(AvatarMark(shape: "star", colour: "blue"), bot: fox) }
        #expect(BotEditorServer.sent(to: old).map(\.method) == ["GET"])
    }
}

@Suite("Bot editor: names and new bots")
struct BotEditorSaveTests {
    @Test func theRevisionIsReadFromTheDirectoryAndMayBeMissing() throws {
        let read = try WorkspaceAPI.decoder.decode(Directory.self, from: Data(#"{"bots":[\#(botJSON(fox, "Fox", revision: 7)),\#(botJSON(owl, "Owl"))],"main":null}"#.utf8))
        #expect(read.bots.map(\.revision) == [7, nil])
        let again = try JSONDecoder().decode(Bot.self, from: JSONEncoder().encode(read.bots[0]))
        #expect(again == read.bots[0])
    }

    @Test func aRenameNamesTheRevisionAndTheOldName() throws {
        let body = WorkspaceAPI.renameBody(makeBot(fox, "Fox", revision: 7), to: "Red fox") as NSDictionary
        let expected = try json(#"{"name":"Red fox","base_revision":7,"base":{"name":"Fox"}}"#)
        #expect(body == expected)
        let older = WorkspaceAPI.renameBody(makeBot(fox, "Fox"), to: "Red fox") as NSDictionary
        let nameOnly = try json(#"{"name":"Red fox"}"#)
        #expect(older == nameOnly, "an older server knows no revisions")
    }

    @Test func addingABotNeverSaysThatItIsTheWholeList() throws {
        // With `replace` the server removes every bot that is not in the list.
        let body = WorkspaceAPI.createBody(id: "new-1", name: "Heron") as NSDictionary
        let expected = try json(#"{"bots":[{"id":"new-1","name":"Heron"}]}"#)
        #expect(body == expected)
        #expect(body["replace"] == nil)
    }

    @Test @MainActor func aNewBotIsRegisteredAloneAndItsAvatarIsStoredAtOnce() async throws {
        let id = "c0c0c0c0-0000-4000-8000-000000000003"
        let api = BotEditorServer.api("create") { sent, _ in
            switch sent.line {
            case "POST /api/bots": return (200, #"{"bots":[\#(botJSON(fox, "Fox", revision: 1)),\#(botJSON(id, "Heron", revision: 1))],"main":null}"#)
            case "GET /api/app/layout": return (200, #"{"revision":7,"layout":\#(storedLayout)}"#)
            case "PUT /api/app/layout":
                let layout = (try? sent.object()["layout"]).flatMap { try? JSONSerialization.data(withJSONObject: $0) } ?? Data("null".utf8)
                return (200, #"{"revision":8,"layout":\#(String(decoding: layout, as: UTF8.self))}"#)
            default: return (404, "{}")
            }
        }
        let store = makeStore(api, bots: [makeBot(fox, "Fox", revision: 1)])
        var draft = store.newBotDraft(id: id)
        #expect(!draft.canSave(among: store.bots), "a bot needs a name")
        draft.name = "  Heron\n"
        let chosen = try #require(draft.mark)
        try await store.save(draft, in: store.connectionID) { draft = $0 }

        let sent = BotEditorServer.sent(to: api)
        #expect(sent.map(\.line) == ["POST /api/bots", "GET /api/app/layout", "PUT /api/app/layout"])
        let created = try sent[0].object()
        #expect(created["replace"] == nil)
        let alone = try json(#"{"bots":[{"id":"\#(id)","name":"Heron"}]}"#)
        #expect(created as NSDictionary == alone)
        #expect(store.bots.map(\.id).sorted() == [fox, id].sorted())
        #expect(store.look(of: makeBot(id, "Heron"))?.avatarMark == chosen)
        #expect(draft.bot?.id == id && !draft.renames && !draft.changesAvatar)
    }

    @Test @MainActor func aBotWhoseAvatarWasNotSavedIsNotCreatedAgain() async throws {
        let id = "c0c0c0c0-0000-4000-8000-000000000004"
        let api = BotEditorServer.api("half") { sent, count in
            switch (sent.line, count) {
            case ("POST /api/bots", _): return (200, #"{"bots":[\#(botJSON(id, "Heron", revision: 1))],"main":null}"#)
            case ("GET /api/app/layout", 0): return (500, #"{"error":"The disk is full."}"#)
            case ("GET /api/app/layout", _): return (200, #"{"revision":0,"layout":null}"#)
            case ("PUT /api/app/layout", _): return (200, #"{"revision":1,"layout":{}}"#)
            default: return (404, "{}")
            }
        }
        let store = makeStore(api)
        var draft = store.newBotDraft(id: id)
        draft.name = "Heron"
        await #expect(throws: WorkspaceAPI.Failure.http(500, "The disk is full.")) {
            try await store.save(draft, in: store.connectionID) { draft = $0 }
        }
        #expect(draft.bot != nil && draft.changesAvatar && draft.canSave(among: store.bots))
        try await store.save(draft, in: store.connectionID) { draft = $0 }
        #expect(BotEditorServer.sent(to: api).count { $0.line == "POST /api/bots" } == 1)
        #expect(!draft.changesAvatar)
    }

    @Test @MainActor func aNameChangedOnTheServerIsShownBeforeItIsReplaced() async throws {
        let api = BotEditorServer.api("rename") { sent, count in
            guard sent.line == "POST /api/bots/\(fox)" else { return (404, "{}") }
            return count == 0
                ? (409, #"{"id":"\#(fox)","conflict":true,"bot":\#(botJSON(fox, "Vulpes", revision: 9))}"#)
                : (200, #"{"bot":\#(botJSON(fox, "Red fox", revision: 10))}"#)
        }
        let store = makeStore(api, bots: [makeBot(fox, "Fox", revision: 7)])
        var draft = BotEditorDraft(editing: store.bots[0], avatar: store.avatar(of: store.bots[0]))
        #expect(!draft.canSave(among: store.bots), "nothing changed yet")
        draft.name = "Red fox"
        await #expect(throws: WorkspaceAPI.BotConflict.self) {
            try await store.save(draft, in: store.connectionID) { draft = $0 }
        }
        #expect(store.bots[0].name == "Vulpes" && draft.name == "Red fox")
        try await store.save(draft, in: store.connectionID) { draft = $0 }
        #expect(store.bots[0].name == "Red fox" && store.bots[0].revision == 10)

        let sent = BotEditorServer.sent(to: api)
        #expect(sent.count == 2, "a rename does not touch the layout")
        let first = try sent[0].object() as NSDictionary, second = try sent[1].object() as NSDictionary
        let onSeven = try json(#"{"name":"Red fox","base_revision":7,"base":{"name":"Fox"}}"#)
        let onNine = try json(#"{"name":"Red fox","base_revision":9,"base":{"name":"Vulpes"}}"#)
        #expect(first == onSeven)
        #expect(second == onNine)
    }

    @Test @MainActor func aRemovedBotConflictDecodesWithoutABotPayload() async throws {
        let removedAPI = BotEditorServer.api("removed-conflict") { sent, _ in
            guard sent.line == "POST /api/bots/\(fox)" else { return (404, "{}") }
            return (409, #"{"id":"\#(fox)","conflict":true,"removed":true}"#)
        }
        let store = makeStore(removedAPI, bots: [makeBot(fox, "Fox", revision: 7)])
        var draft = BotEditorDraft(editing: store.bots[0], avatar: store.avatar(of: store.bots[0]))
        draft.name = "Red fox"
        do {
            try await store.save(draft, in: store.connectionID) { draft = $0 }
            Issue.record("expected BotConflict for removed bot")
        } catch let conflict as WorkspaceAPI.BotConflict {
            #expect(conflict.removed == true)
            #expect(conflict.bot == nil)
            #expect(conflict.errorDescription == L10n.tr("This bot was removed on the server."))
        }

        // Unrelated 409 bodies must not decode as BotConflict.
        let unrelated = Data(#"{"kind":"not_ready","error":"busy"}"#.utf8)
        #expect((try? JSONDecoder().decode(WorkspaceAPI.BotConflict.self, from: unrelated)) == nil)
    }

    @Test @MainActor func namesAreCheckedAsTheServerDoes() {
        let bots = [makeBot(fox, "Fox"), makeBot(owl, "Owl")]
        var draft = BotEditorDraft(editing: bots[0], avatar: BotListModel.avatar(nil, botID: fox))
        draft.name = "owl"
        #expect(draft.nameProblem(among: bots) != nil, "bots write to each other by name")
        draft.name = "FOX"
        #expect(draft.nameProblem(among: bots) == nil && draft.canSave(among: bots))
        draft.name = String(repeating: "x", count: 41)
        #expect(!draft.canSave(among: bots))
        draft.name = String(repeating: "x", count: 40)
        #expect(draft.canSave(among: bots))
        draft.name = "Red\tfox\n"
        #expect(draft.cleanName == "Red fox")
        draft.name = "👩‍💻"
        #expect(draft.cleanName == "👩‍💻", "only control characters go")
        draft.name = " \n"
        #expect(!draft.canSave(among: bots))
    }
}

@Suite("Bot editor: avatars and bubbles")
struct BotEditorLookTests {
    @Test @MainActor func aNewBotStartsWithAnAvatarNobodyHas() throws {
        let store = makeStore(BotEditorServer.api("unused") { _, _ in (404, "{}") })
        var bots: [Bot] = [], drawn = Set<UnusedAvatar.Drawn>()
        for index in 0..<40 {
            let bot = makeBot("bot-\(index)", "Bot \(index)")
            bots.append(bot)
            guard case .mark(let shape, let colour) = store.avatar(of: bot).look else { Issue.record("a bot without a stored look shows a mark"); return }
            drawn.insert(.init(shape: shape, colour: colour))
        }
        store.bots = bots
        for index in 0..<40 {
            let mark = try #require(store.newBotDraft(id: "new-\(index)").mark)
            let colour = try #require(AvatarColour(rawValue: mark.colour))
            #expect(!drawn.contains(.init(shape: mark.shape, colour: colour)))
        }
        #expect(UnusedAvatar.paletteSize == 180)
        // "hex" and "hexagon" draw the same body, so one counts as the other.
        let all = UnusedAvatar.shapes.flatMap { shape in UnusedAvatar.colours.map { AvatarLook.mark(shape: shape, colour: $0) } }
        let hexagon = AvatarLook.mark(shape: "hexagon", colour: .red), star = AvatarLook.mark(shape: "star", colour: .blue)
        let looks = all.filter { $0 != hexagon && $0 != star }
        #expect(BotEditorDraft(newBot: "a", besides: looks + [star]).look == hexagon)
        #expect(BotEditorDraft(newBot: "a", besides: looks + [.mark(shape: "hex", colour: .red)]).look == star)
    }

    @Test func choosingAShapeKeepsTheColourAndTheOtherWayRound() {
        let avatar = BotListModel.Avatar(look: .mark(shape: "blob", colour: .green), seed: "s", accent: nil)
        var draft = BotEditorDraft(editing: makeBot(fox, "Fox"), avatar: avatar)
        #expect(!draft.changesAvatar)
        draft.choose(shape: "star")
        #expect(draft.mark == AvatarMark(shape: "star", colour: "green") && draft.changesAvatar)
        draft.choose(colour: .blue)
        #expect(draft.mark == AvatarMark(shape: "star", colour: "blue"))

        // A classic avatar is only replaced when the person picks a mark.
        let classic = BotEditorDraft(editing: makeBot(fox, "Fox"), avatar: .init(look: .classic(.faceSky), seed: "s", accent: nil))
        #expect(classic.mark == nil && !classic.changesAvatar)
    }

    @Test func thePersonsWordsReadOnEveryBotsColour() {
        let marks = AvatarColour.allCases.map { BotListModel.Avatar(look: .mark(shape: "blob", colour: $0), seed: "s", accent: nil) }
        let accents: [String?] = [nil, "#FFFFFF", "#000000", "#FFFF00", "#0A84FF", "nonsense"]
        let classics = accents.map { BotListModel.Avatar(look: .classic(.faceCoral), seed: "s", accent: $0) }
        for avatar in marks + classics {
            let tint = ChatBubbleTint(avatar: avatar)
            for opacity in [1, 0.68, 0.55] {
                #expect(RGB.black.contrast(with: tint.light.over(.white, opacity: opacity)) >= 7, "\(avatar)")
                #expect(RGB.white.contrast(with: tint.dark.over(.black, opacity: opacity)) >= 7, "\(avatar)")
            }
        }
        let green = ChatBubbleTint(avatar: .init(look: .mark(shape: "blob", colour: .green), seed: "s", accent: nil))
        let blue = ChatBubbleTint(avatar: .init(look: .mark(shape: "blob", colour: .blue), seed: "s", accent: nil))
        #expect(green != blue && green != .neutral)
        // The Mac's rule: the avatar's swatch, 11% over a light chat and 20% over a dark one.
        #expect(blue.light.hex == AvatarColour.blue.swatch(dark: false).over(Palette.rgb(Palette.chat, dark: false), opacity: 0.11).hex)
        #expect(blue.dark.hex == AvatarColour.blue.swatch(dark: true).over(Palette.rgb(Palette.chat, dark: true), opacity: 0.20).hex)
    }

    @Test func aBubbleIsDrawnAgainWhenTheBotsColourChanges() {
        let line = ChatLine(id: "1", role: .person, text: "Hi", atMs: 0)
        let green = ChatBubbleTint(avatar: .init(look: .mark(shape: "blob", colour: .green), seed: "s", accent: nil))
        let blue = ChatBubbleTint(avatar: .init(look: .mark(shape: "blob", colour: .blue), seed: "s", accent: nil))
        #expect(LineView(line: line, tint: green, choose: { _, _ in true }) == LineView(line: line, tint: green, choose: { _, _ in true }))
        #expect(LineView(line: line, tint: green, choose: { _, _ in true }) != LineView(line: line, tint: blue, choose: { _, _ in true }))
    }

    @Test func theEditorSpeaksEveryLanguage() throws {
        let sentences = ["New bot", "Edit bot", "Edit name or avatar", "Shape", "Color", "SwarmHub for Mac shows the same name and avatar.",
                         "Use a name of up to %lld characters.", "Another bot already has this name.", "This bot was removed on the server.",
                         "This bot is now called “%@” on the server. Save again to use your name.",
                         "The bot was created, but its avatar wasn’t saved. %@",
                         "This server is too old to keep avatars. Update SwarmHub on the server.",
                         "The avatar wasn’t saved: the bot list kept changing on another device. Try again.",
                         "Tap + to create one. Bots from SwarmHub for Mac appear here too.", "Not connected to server."]
        let words = ["Name", "Create", "Save", "Cancel", "More", "Model", "Mission", "Rules & Playbooks"]
            + UnusedAvatar.shapes.map { AvatarKitMap.body(for: $0).type.preset.label } + AvatarColour.allCases.map { $0.rawValue.capitalized }
        for locale in L10n.supportedLocales {
            let url = try #require(L10n.bundle(forLocale: locale)?.url(forResource: "Localizable", withExtension: "strings"))
            let strings = try #require(try PropertyListSerialization.propertyList(from: Data(contentsOf: url), format: nil) as? [String: String])
            for key in sentences + words { #expect(strings[key]?.isEmpty == false, "Missing '\(key)' in \(locale).lproj") }
            guard locale != "en" else { continue }
            for key in sentences where !["Color"].contains(key) { #expect(strings[key] != key, "\(locale) says '\(key)' in English") }
        }
    }
}
