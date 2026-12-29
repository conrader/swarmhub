import Foundation
import SwiftUI
import Testing
@testable import SwarmHub

private let chatBot = Bot(id: "a", name: "Alpha", agentName: "alpha", main: false, template: "codex", model: "", instructions: "")
private let chatSession = SessionRef(core: "c", address: "t1", createdMs: 1)

/// Every response is synthetic. Requests stay held until the test releases them,
/// so no assertion about interleavings depends on network or simulator speed.
private final class ChatRequests: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var pending: [ChatRequests] = []
    nonisolated(unsafe) private static var unexpected: [String: [String]] = [:]

    /// Count and immediately answer stray requests so a broken guard fails deterministically.
    @MainActor static func expectNoRequests(to hosts: [String], during action: @MainActor () async throws -> Void) async rethrows {
        lock.withLock { for host in hosts { unexpected[host] = [] } }
        defer {
            let paths = lock.withLock { hosts.flatMap { unexpected.removeValue(forKey: $0) ?? [] } }
            #expect(paths.isEmpty)
        }
        try await action()
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        let stray = Self.lock.withLock {
            if let url = request.url, let host = url.host, Self.unexpected[host] != nil {
                Self.unexpected[host]?.append(url.path)
                return true
            }
            Self.pending.append(self)
            return false
        }
        if stray { finish("{}") }
    }
    override func stopLoading() { Self.lock.withLock { Self.pending.removeAll { $0 === self } } }

    static func next(_ path: String, host: String) async throws -> ChatRequests {
        for _ in 0..<500 {
            if let found = lock.withLock({
                pending.firstIndex { $0.request.url?.path == path && $0.request.url?.host == host }.map { pending.remove(at: $0) }
            }) { return found }
            try await Task.sleep(for: .milliseconds(10))
        }
        throw NSError(domain: "Expected fixture request " + path, code: 1)
    }

    func finish(_ json: String, status: Int = 200) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(json.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    func loseResponse() { client?.urlProtocol(self, didFailWithError: URLError(.timedOut)) }

    func jsonBody() -> [String: Any]? {
        let data: Data
        if let body = request.httpBody {
            data = body
        } else if let stream = request.httpBodyStream {
            stream.open()
            defer { stream.close() }
            var collected = Data()
            var buffer = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let read = stream.read(&buffer, maxLength: buffer.count)
                if read <= 0 { break }
                collected.append(buffer, count: read)
            }
            data = collected
        } else {
            return nil
        }
        return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
    }
}

@MainActor private struct ChatFixture {
    let host = UUID().uuidString.lowercased() + ".test"
    let store: MobileStore
    let connection: UUID
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let workspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1}],"templates":[]}"#
    let emptyFeed = #"{"items":[],"more":false}"#
    let oldPage = #"{"items":[{"id":10,"kind":"task","state":"sent","text":"repeat","at_ms":10}],"before":10}"#
    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [ChatRequests.self]
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: "fixture")
        api.session = URLSession(configuration: config)
        store = MobileStore(api: api, journalDirectory: directory)
        connection = store.connectionID
    }
    func next(_ path: String) async throws -> ChatRequests { try await ChatRequests.next(path, host: host) }
    func open() async throws {
        let open = Task { await store.loadChat(chatBot, in: connection) }
        try await next("/api/workspace").finish(workspace)
        try await next("/api/history/c/t1/1").finish(oldPage)
        await open.value
        let notices = Task { await store.loadNotices(chatBot, in: connection) }
        let feed = try await next("/api/bots/history")
        #expect(store.chats["a"]?.lines.last?.id == "h10", "first paint is independent of the held notice feed")
        feed.finish(emptyFeed)
        await notices.value
    }
}

@MainActor @Test func twoSendsSurviveHeldPaginationAndARefreshAndKeepANewerDraft() async throws {
    let f = ChatFixture()
    try await f.open()
    let older = Task { await f.store.loadOlder(chatBot, in: f.connection) }
    let old = try await f.next("/api/history/c/t1/1")
    #expect(old.request.url?.query == "before=10&markup=0")
    let refresh = Task { await f.store.loadChat(chatBot, in: f.connection) }
    let held = try await f.next("/api/history/c/t1/1")

    f.store.setDraft("repeat", for: chatBot, in: f.connection)
    let first = try #require(f.store.submit("repeat", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    let post = try await f.next("/api/agents/t1/1/messages")
    f.store.setDraft("second", for: chatBot, in: f.connection)
    let second = try #require(f.store.submit("second", to: chatBot, in: f.connection))
    f.store.setDraft("newer draft", for: chatBot, in: f.connection)
    held.finish(f.oldPage)
    await refresh.value
    old.finish(#"{"items":[{"id":3,"kind":"reply","text":"earlier","state":"saved","at_ms":3}],"before":null}"#)
    await older.value
    #expect(f.store.chats["a"]?.lines.map(\.text) == ["earlier", "repeat", "repeat", "second"])
    post.finish(#"{"task_id":11,"queued":true,"started":null}"#, status: 202)
    await first.value
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").loseResponse()
    await second.value
    let loaded = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(#"{"items":[{"id":11,"kind":"task","text":"repeat","state":"sent","at_ms":11},{"id":12,"kind":"task","text":"second","state":"sent","at_ms":12}],"before":11}"#)
    await loaded.value
    let chat = try #require(f.store.chats["a"])
    #expect(chat.lines.filter { $0.text == "repeat" }.map(\.id) == ["h10", "h11"])
    #expect(chat.lines.first?.text == "earlier")
    #expect(chat.draft == "newer draft")
    #expect(chat.outbox.count == 1 && chat.outbox.first?.text == "second")
    #expect(!chat.canSend("second"), "a successful poll cannot prove whose matching task was accepted after a lost response")
    #expect(f.store.submit("second", to: chatBot, in: f.connection) == nil)
}

@MainActor @Test func blockedBeforePostAndLaunchWithoutAcknowledgementPreserveTheDraft() async throws {
    let f = ChatFixture()
    f.store.setDraft("hello", for: chatBot, in: f.connection)
    let blocked = try #require(f.store.submit("hello", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(#"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"blocked"}}],"templates":[]}"#)
    await blocked.value
    #expect(f.store.chats["a"]?.lines.last?.delivery?.label.hasPrefix(MessageDelivery.failureLabel) == true)
    #expect(f.store.chats["a"]?.draft == "hello")
    let launch = try #require(f.store.submit("hello", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(#"{"core":"c","agents":[],"templates":[{"name":"codex"}]}"#)
    try await f.next("/api/profiles").finish("[]")
    try await f.next("/api/agents").finish(#"{"address":"t2","created_ms":20}"#, status: 201)
    await launch.value
    #expect(f.store.chats["a"]?.lines.last?.delivery?.label.hasPrefix("Delivery unconfirmed") == true)
    #expect(f.store.chats["a"]?.draft == "hello")
    #expect(f.store.submit("hello", to: chatBot, in: f.connection) == nil)
}

@Test func receiptSemanticsMatchTheServer() throws {
    let receipt = try WorkspaceAPI.decoder.decode(MessageReceipt.self, from: Data(#"{"started":false,"status":"idle","task_id":19}"#.utf8))
    #expect(receipt.taskId == 19 && receipt.delivery.label.hasPrefix("Delivery unconfirmed"))
    let first = try WorkspaceAPI.decoder.decode(Launched.self, from: Data(#"{"address":"t2","created_ms":1,"open_code_first_task":"uncertain","first_message":{"sent":false}}"#.utf8))
    #expect(first.delivery.label.hasPrefix("Delivery unconfirmed"))
    #expect(MessageReceipt(started: true).delivery == .accepted)
}

@Test func opensFollowingAndOnlyOffersJumpWhileReadingAwayFromTheEnd() {
    var viewport = ChatViewport()
    #expect(viewport.following && !viewport.showsJump)
    viewport.phaseChanged(.interacting, nearBottom: true)
    viewport.phaseChanged(.interacting, nearBottom: false)
    viewport.phaseChanged(.idle, nearBottom: false)
    #expect(!viewport.following && viewport.showsJump)
    viewport.phaseChanged(.animating, nearBottom: false)
    #expect(!viewport.following)
    viewport.jump()
    #expect(viewport.following && !viewport.showsJump)
    viewport.phaseChanged(.idle, nearBottom: true)
    #expect(!viewport.showsJump)
}

@MainActor @Test func cancelledOpenCannotOverwriteANewerOpenOfTheSameBot() async throws {
    let f = ChatFixture()
    let stale = Task { await f.store.loadChat(chatBot, in: f.connection) }
    let oldWorkspace = try await f.next("/api/workspace")
    try await f.open()
    oldWorkspace.finish(#"{"core":"c","agents":[],"templates":[]}"#, status: 500)
    await stale.value
    #expect(f.store.chats["a"]?.problem == nil)
    #expect(f.store.chats["a"]?.lines.last?.id == "h10")
}

@MainActor private final class TranscriptFixtureModel: ObservableObject {
    @Published var chat: MobileStore.Chat
    init(chat: MobileStore.Chat) { self.chat = chat }
}

private struct TranscriptFixtureView: View {
    @ObservedObject var model: TranscriptFixtureModel
    var body: some View { ChatTranscriptView(chat: model.chat, loadOlder: {}, answer: { _, _, _ in false }) }
}

@MainActor @Test func iPhoneTranscriptLandsAtTheBottomAfterLayoutAndFollowsLongerReplies() async throws {
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    let rows = (1...30).map { id in
        HistoryPage.Item(id: id, kind: "reply", state: "sent", text: "Fixture message \(id)\n" + String(repeating: "A line of text. ", count: 15), atMs: Int64(id))
    }
    chat.apply(HistoryPage(items: rows, before: 1))
    chat.rebuild()
    let scene = try #require(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
    let window = UIWindow(windowScene: scene)
    let model = TranscriptFixtureModel(chat: chat)
    let host = UIHostingController(rootView: TranscriptFixtureView(model: model))
    window.rootViewController = host
    window.isHidden = false
    defer { window.isHidden = true; window.rootViewController = nil }

    func scrollView(in view: UIView) -> UIScrollView? {
        if let scroll = view as? UIScrollView { return scroll }
        for child in view.subviews { if let scroll = scrollView(in: child) { return scroll } }
        return nil
    }
    func waitUntil(_ condition: () -> Bool) async throws -> Bool {
        let deadline = ContinuousClock.now.advanced(by: .seconds(3))
        repeat {
            window.layoutIfNeeded()
            if condition() { return true }
            try await Task.sleep(for: .milliseconds(16))
        } while ContinuousClock.now < deadline
        return false
    }
    func gap(_ scroll: UIScrollView) -> CGFloat {
        scroll.contentSize.height + scroll.adjustedContentInset.bottom - scroll.contentOffset.y - scroll.bounds.height
    }
    try #require(try await waitUntil {
        guard let scroll = scrollView(in: host.view) else { return false }
        return scroll.contentSize.height > 2 * scroll.bounds.height && abs(gap(scroll)) < 4
    })
    let scroll = try #require(scrollView(in: host.view))
    let originalHeight = scroll.contentSize.height
    let growing = HistoryPage.Item(id: 30, kind: "reply", state: "sent", text: String(repeating: "Growing reply\n", count: 120), atMs: 30)
    chat.apply(HistoryPage(items: [growing], before: 30))
    model.chat = chat
    try #require(try await waitUntil {
        scroll.contentSize.height > originalHeight + scroll.bounds.height && abs(gap(scroll)) < 4
    }, "Growing reply gap \(gap(scroll)), height \(scroll.contentSize.height), original \(originalHeight)")
    print("Same-ID growth: \(originalHeight) to \(scroll.contentSize.height) pt, bottom gap \(gap(scroll)) pt")
}

@MainActor @Test func legacySuccessCannotConsumeAnOldEqualTaskOrTheSameJournalRowTwice() {
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    func row(_ id: Int) -> HistoryPage.Item { .init(id: id, kind: "task", state: "sent", text: "again", atMs: Int64(id)) }
    chat.apply(.init(items: [row(3)], before: nil))
    let first = MobileStore.Chat.Outgoing(id: "local1", text: "again", atMs: 4, draftRevision: 1, delivery: .accepted, session: chatSession, baseline: 3)
    let second = MobileStore.Chat.Outgoing(id: "local2", text: "again", atMs: 5, draftRevision: 2, delivery: .accepted, session: chatSession, baseline: 3)
    chat.outbox = [first, second]
    chat.rebuild()
    #expect(chat.outbox.count == 2)
    chat.apply(.init(items: [row(3), row(4)], before: nil))
    #expect(chat.outbox.map(\.id) == ["local2"])
    #expect(chat.lines.first { $0.id == "h4" }?.displayID == "local1")
    chat.rebuild()
    #expect(chat.outbox.map(\.id) == ["local2"])
    chat.apply(.init(items: [row(4), row(5)], before: 4))
    #expect(chat.outbox.isEmpty)
    #expect(chat.lines.first { $0.id == "h5" }?.displayID == "local2")
}

@MainActor @Test func disjointTailKeepsTheGapAndPreviouslyReadRowsPageable() {
    var chat = MobileStore.Chat()
    func page(_ ids: ClosedRange<Int>, before: Int?) -> HistoryPage {
        .init(items: ids.map { .init(id: $0, kind: "reply", state: "sent", text: "Fixture", atMs: Int64($0)) }, before: before)
    }
    chat.apply(page(31...60, before: 31))
    chat.apply(page(1...30, before: nil), before: 31)
    chat.apply(page(81...110, before: 81))
    #expect(chat.before == 81 && chat.lines.count == 90)
    chat.apply(page(51...80, before: 51), before: 81)
    #expect(chat.before == nil && chat.lines.count == 110 && Set(chat.lines.map(\.id)).count == 110)
}

@MainActor @Test func aHeldOrCancelledReadReceiptCannotHoldTheNextPageOrAdvanceItsCursor() async throws {
    let f = ChatFixture()
    func poll(through id: Int) async throws {
        let load = Task { await f.store.loadChat(chatBot, in: f.connection) }
        if f.store.chats["a"]?.session == nil { try await f.next("/api/workspace").finish(f.workspace) }
        try await f.next("/api/history/c/t1/1").finish(f.oldPage)
        await load.value
        let notice = Task { await f.store.loadNotices(chatBot, in: f.connection) }
        let feed = try await f.next("/api/bots/history")
        #expect(f.store.chats["a"]?.lines.first?.id == "h10")
        feed.finish("""
        {"items":[{"id":\(id),"kind":"notice","text":"fixture","at_ms":20,"unread":true}],"more":false}
        """)
        await notice.value
    }
    try await poll(through: 20)
    let first = Task { await f.store.acknowledgeWhileOpen(chatBot, through: 20, in: f.connection) }
    _ = try await f.next("/api/bots/a/read")
    try await poll(through: 26)
    #expect(f.store.chats["a"]?.readTarget == 26)
    #expect(f.store.chats["a"]?.acknowledgedThrough == 0)
    first.cancel()
    await first.value
    #expect(f.store.chats["a"]?.acknowledgedThrough == 0)
    let second = Task { await f.store.acknowledgeWhileOpen(chatBot, through: 26, in: f.connection) }
    try await f.next("/api/bots/a/read").finish(#"{"read_through":26}"#)
    await second.value
    #expect(f.store.chats["a"]?.acknowledgedThrough == 26)
    try await poll(through: 21)
    #expect(f.store.chats["a"]?.readTarget == 26)
    // An already confirmed cursor returns without another POST.
    await f.store.acknowledgeWhileOpen(chatBot, through: 26, in: f.connection)
}

@MainActor @Test func aLateOlderPageCannotResurrectAnItemHiddenByTheCurrentTail() {
    var chat = MobileStore.Chat()
    func reply(_ id: Int, _ text: String) -> HistoryPage.Item {
        .init(id: id, kind: "reply", state: "sent", text: text, atMs: Int64(id))
    }
    chat.apply(.init(items: [reply(20, "old"), reply(30, "newest")], before: 20))
    chat.apply(.init(items: [reply(15, ""), reply(20, "updated"), reply(30, "newest")], before: 15))
    chat.apply(.init(items: [reply(5, "earlier"), reply(15, "outdated")], before: nil), before: 20)
    #expect(chat.before == nil)
    #expect(chat.lines.map(\.text) == ["earlier", "updated", "newest"])
}

@MainActor @Test func supersededFeedCannotScheduleAReadOrReplaceTheNewerSession() async throws {
    let f = ChatFixture()
    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    await open.value
    let notices = Task { await f.store.loadNotices(chatBot, in: f.connection) }
    let held = try await f.next("/api/bots/history")
    let replacement = Task { await f.store.refreshChatIdentity(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(#"{"core":"c","agents":[],"templates":[]}"#)
    try await f.next("/api/profiles").finish(#"[{"id":1,"runtime_name":"alpha","sessions":[{"core":"c","address":"t2","created_ms":2}]}]"#)
    try await f.next("/api/history/c/t2/2").finish(#"{"items":[{"id":1,"kind":"task","state":"sent","text":"replacement","at_ms":10}],"before":null}"#)
    await replacement.value
    let replacementNotices = Task { await f.store.loadNotices(chatBot, in: f.connection) }
    let newFeed = try await f.next("/api/bots/history")
    #expect(f.store.chats["a"]?.lines.map(\.text) == ["replacement"])
    newFeed.finish(f.emptyFeed)
    await replacementNotices.value
    held.finish(#"{"items":[{"id":999,"kind":"notice","text":"stale","at_ms":20,"unread":true}],"more":false}"#)
    await notices.value
    #expect(f.store.chats["a"]?.readTarget == nil)
    #expect(f.store.chats["a"]?.lines.map(\.text) == ["replacement"])
}

@MainActor @Test func legacyQueueKeepsDraftAndOnlyAnExplicitReviewUnlocksIt() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.setDraft("repeat", for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("repeat", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").finish("{}", status: 202)
    await write.value
    let item = try #require(f.store.chats["a"]?.outbox.first)
    #expect(item.needsReview && item.taskID == nil)
    #expect(f.store.chats["a"]?.draft == "repeat")
    #expect(f.store.submit("repeat", to: chatBot, in: f.connection) == nil)
    f.store.setDraft("another draft", for: chatBot, in: f.connection)
    f.store.allowAnotherSend(item.id, for: chatBot, in: f.connection)
    #expect(f.store.chats["a"]?.canSend("repeat") == true)
    #expect(f.store.chats["a"]?.outbox.count == 1 && f.store.chats["a"]?.draft == "another draft")
}

@MainActor @Test func legacyMatchingUsesThePreflightOfTheActualDestination() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.setDraft("repeat", for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("repeat", to: chatBot, in: f.connection))
    let changed = f.workspace.replacingOccurrences(of: "t1", with: "t2")
    try await f.next("/api/workspace").finish(changed)
    let oldTwin = #"{"items":[{"id":85,"kind":"task","state":"sent","text":"repeat","at_ms":10}],"before":null}"#
    try await f.next("/api/history/c/t2/1").finish(oldTwin)
    try await f.next("/api/agents/t2/1/messages").finish(#"{"started":true}"#)
    await write.value
    let reload = Task { await f.store.refreshChatIdentity(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(changed)
    try await f.next("/api/history/c/t2/1").finish(oldTwin)
    await reload.value
    let item = try #require(f.store.chats["a"]?.outbox.first)
    #expect(item.baseline == 85 && item.session?.address == "t2")
    #expect(f.store.chats["a"]?.lines.first { $0.id == "h85" }?.localID == nil)
}

@MainActor @Test func onlyVerifiedWriteRefusalsEnableImmediateRetry() async throws {
    for (body, status, refused) in [
        (#"{"error":"Herdr Core changed. The task was not sent."}"#, 409, true),
        (#"{"error":"Agent is starting","kind":"not_ready"}"#, 409, true),
        (#"{"error":"Waiting for input","outcome":"not_sent","task_id":17}"#, 409, true),
        (#"{"error":"Connection lost","outcome":"unconfirmed","task_id":17}"#, 409, false),
        (#"{"error":"Some other conflict"}"#, 409, false),
        (#"{"error":"The workspace could not access its saved history. Check the workspace server."}"#, 500, true),
        (#"{"error":"Unknown server error"}"#, 500, false)
    ] {
        let f = ChatFixture()
        f.store.setDraft("fixture", for: chatBot, in: f.connection)
        let write = try #require(f.store.submit("fixture", to: chatBot, in: f.connection))
        try await f.next("/api/workspace").finish(f.workspace)
        try await f.next("/api/history/c/t1/1").finish(f.oldPage)
        try await f.next("/api/agents/t1/1/messages").finish(body, status: status)
        await write.value
        let chat = try #require(f.store.chats["a"])
        #expect(chat.draft == "fixture" && chat.canSend("fixture") == refused)
        #expect(chat.outbox.first?.needsReview == !refused)
        #expect(f.store.hasConfirmedSendFailure(for: chatBot, in: f.connection) == refused)
        if body.contains("task_id") { #expect(chat.outbox.first?.taskID == 17) }
    }
}

@MainActor @Test func anUnobservedStartKeepsTheDraftAndPreventsImmediateResend() async throws {
    let f = ChatFixture()
    let draft = "Keep this draft."
    f.store.setDraft(draft, for: chatBot, in: f.connection)
    let write = try #require(f.store.submit(draft, to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":17,"started":false,"status":"idle"}"#)
    await write.value
    let item = try #require(f.store.outstandingReceipts["a"]?.first)
    #expect(item.taskID == 17 && item.needsReview)
    #expect(f.store.chats["a"]?.draft == draft && f.store.chats["a"]?.canSend(draft) == false)

    let lookup = Task { await f.store.refreshReceipt(item, for: "a", in: f.connection) }
    let history = try await f.next("/api/history/c/t1/1")
    #expect(history.request.url?.query == "before=18&markup=0")
    history.finish(#"{"items":[{"id":17,"kind":"task","state":"start_not_observed","text":"Keep this draft.","at_ms":17}],"before":null}"#)
    await lookup.value
    let api = try #require(f.store.api)
    let restored = try #require(MobileStore(api: api, journalDirectory: f.directory).chats["a"])
    #expect(restored.draft == draft && !restored.canSend(draft))
    #expect(restored.outbox.first?.taskID == 17 && restored.outbox.first?.needsReview == true)
    #expect(restored.outbox.first?.delivery == .uncertain("The server has not confirmed delivery."))
}

@MainActor @Test func trackedTaskOutsideTheTailSettlesAcrossAnOverlappingSessionSwitch() async throws {
    let f = ChatFixture()
    try await f.open()
    let write = try #require(f.store.submit("outstanding", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":11}"#, status: 202)
    await write.value
    let item = try #require(f.store.chats["a"]?.outbox.first)
    let read = Task { await f.store.refreshReceipt(item, for: chatBot.id, in: f.connection) }
    let pending = try await f.next("/api/history/c/t1/1")
    #expect(pending.request.url?.query == "before=12&markup=0")
    let next = Task { await f.store.refreshChatIdentity(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace.replacingOccurrences(of: "t1", with: "t2"))
    try await f.next("/api/history/c/t2/1").finish(#"{"items":[{"id":90,"kind":"reply","text":"current session","state":"sent","at_ms":90}],"before":90}"#)
    await next.value
    #expect(f.store.chats["a"]?.outbox.count == 1)
    pending.finish(#"{"items":[{"id":11,"kind":"task","state":"sent","text":"outstanding","at_ms":11}],"before":null}"#)
    await read.value
    #expect(f.store.chats["a"]?.outbox.isEmpty == true)
    #expect(f.store.chats["a"]?.lines.map(\.text) == ["current session"])
}

@MainActor @Test func aFailedSlowNoticeReadLeavesSuccessfulEmptyHistoryLoaded() async throws {
    let f = ChatFixture()
    try await f.open()
    let notices = Task { await f.store.loadNotices(chatBot, in: f.connection) }
    let held = try await f.next("/api/bots/history")
    let reload = Task { await f.store.refreshChatIdentity(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace.replacingOccurrences(of: "t1", with: "empty"))
    try await f.next("/api/history/c/empty/1").finish(#"{"items":[],"before":null}"#)
    await reload.value
    #expect(f.store.chats["a"]?.loaded == true && f.store.chats["a"]?.lines.isEmpty == true)
    held.finish("{}", status: 500)
    await notices.value
    let failed = Task { await f.store.loadNotices(chatBot, in: f.connection) }
    try await f.next("/api/bots/history").finish("{}", status: 500)
    await failed.value
    #expect(f.store.chats["a"]?.problem == nil && f.store.chats["a"]?.loaded == true)
}


@MainActor @Test func aLateTailPageCannotReopenASettledReceipt() throws {
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    let item = MobileStore.Chat.Outgoing(id: "local", text: "tracked", atMs: 2, draftRevision: 0,
                                         delivery: .queued, session: chatSession, taskID: 2)
    chat.outbox = [item]
    let pending = HistoryPage.Item(id: 2, kind: "task", state: "pending", text: "tracked", atMs: 2)
    let sent = HistoryPage.Item(id: 2, kind: "task", state: "sent", text: "tracked", atMs: 2)
    chat.apply(.init(items: [.init(id: 80, kind: "reply", state: "sent", text: "later", atMs: 80)], before: 80))
    let applied = chat.settle(item, with: sent)
    #expect(applied)
    chat.apply(.init(items: [pending], before: 2))
    #expect(chat.outbox.isEmpty && chat.lines.first?.displayID == "local" && chat.lines.first?.delivery == nil)
    let reopened = chat.settle(item, with: pending)
    #expect(!reopened)
}

@MainActor @Test func aLegacyReceiptWithoutAPreflightStaysUnconfirmed() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.setDraft("repeat", for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("repeat", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").loseResponse()
    try await f.next("/api/agents/t1/1/messages").finish(#"{"started":true}"#)
    await write.value
    let chat = try #require(f.store.chats["a"])
    #expect(chat.draft == "repeat" && chat.outbox.first?.needsReview == true)
    #expect(!chat.canSend("repeat") && chat.lines.first { $0.id == "h10" }?.localID == nil)
}

@MainActor @Test func restartDuringHeldPostRestoresQueuedTextAndScopesTheJournal() async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let otherBot = Bot(id: "b", name: "Beta", agentName: "beta", main: false, template: "", model: "", instructions: "")
    let first = "  first\n"
    let second = " second\nline two  "
    let draft = " an unfinished thought\n"
    f.store.setDraft(first, for: chatBot, in: f.connection)
    let one = try #require(f.store.submit(first, to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    let held = try await f.next("/api/agents/t1/1/messages")
    f.store.setDraft(second, for: chatBot, in: f.connection)
    let two = try #require(f.store.submit(second, to: chatBot, in: f.connection))
    f.store.setDraft(draft, for: chatBot, in: f.connection)
    f.store.setDraft("different bot", for: otherBot, in: f.connection)

    let restarted = MobileStore(api: api, journalDirectory: f.directory)
    let chat = try #require(restarted.chats["a"])
    #expect(chat.draft == draft && restarted.chats["b"]?.draft == "different bot")
    #expect(chat.outbox.map(\.text) == [first, second])
    #expect(chat.outbox[0].needsReview && chat.outbox[0].session == chatSession && !chat.canSend(first))
    #expect(chat.outbox[1].delivery.isFailure && chat.canSend(second) && !chat.sending)
    let otherAccount = WorkspaceAPI(base: api.base, token: "another-pairing")
    let otherWorkspace = WorkspaceAPI(base: URL(string: "https://other.example")!, token: api.token)
    for pairing in [otherAccount, otherWorkspace] {
        let isolated = MobileStore(api: pairing, journalDirectory: f.directory)
        #expect(isolated.chats.isEmpty)
    }
    let file = ChatJournal.file(for: api, directory: f.directory)
    #expect(!(try String(contentsOf: file, encoding: .utf8)).contains(api.token))
    #expect(try f.directory.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true)
    #if !targetEnvironment(simulator)
    // Apple's simulator has no protected-data keybag. Check the actual protection class on device.
    let protection = try FileManager.default.attributesOfItem(atPath: file.path)[.protectionKey]
    #expect(protection as? FileProtectionType == .complete || protection as? String == FileProtectionType.complete.rawValue)
    #endif

    // Finish the original instance's held requests so the fixture leaves no work behind.
    held.loseResponse()
    await one.value
    try await f.next("/api/workspace").finish("{}", status: 500)
    await two.value
}

@MainActor @Test func aReceiptSurvivesRestartAndIsSettledWithoutPosting() async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    f.store.setDraft("queued", for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("queued", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":42}"#, status: 202)
    await write.value
    let restored = MobileStore(api: api, journalDirectory: f.directory)
    let receipt = try #require(restored.outstandingReceipts["a"]?.first)
    #expect(receipt.taskID == 42 && receipt.session == chatSession && receipt.delivery == .queued)
    let check = Task { await restored.refreshReceipt(receipt, for: "a", in: restored.connectionID) }
    let lookup = try await f.next("/api/history/c/t1/1")
    #expect(lookup.request.url?.query == "before=43&markup=0")
    lookup.finish(#"{"items":[{"id":42,"kind":"task","state":"sent","text":"queued","at_ms":42}],"before":null}"#)
    await check.value
    #expect(MobileStore(api: api, journalDirectory: f.directory).chats["a"]?.outbox.isEmpty == true)
}

@MainActor @Test func cachedReopenPaintsDuringHeldRosterAndDropsLateHistoryAfterSessionSwitch() async throws {
    let f = ChatFixture()
    try await f.open()
    let identity = Task { await f.store.refreshChatIdentity(chatBot, in: f.connection) }
    let roster = try await f.next("/api/workspace")
    let reopen = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(#"{"items":[{"id":11,"kind":"reply","state":"sent","text":"fresh","at_ms":11}],"before":10}"#)
    await reopen.value
    #expect(f.store.chats["a"]?.lines.last?.text == "fresh")
    let stale = Task { await f.store.loadChat(chatBot, in: f.connection) }
    let oldPage = try await f.next("/api/history/c/t1/1")
    roster.finish(f.workspace.replacingOccurrences(of: "t1", with: "t2"))
    let replacement = try await f.next("/api/history/c/t2/1")
    oldPage.finish(f.oldPage)
    await stale.value
    #expect(f.store.chats["a"]?.session?.address == "t2" && f.store.chats["a"]?.lines.isEmpty == true)
    replacement.finish(#"{"items":[{"id":1,"kind":"reply","state":"sent","text":"new destination","at_ms":1}],"before":null}"#)
    await identity.value
    #expect(f.store.chats["a"]?.lines.map(\.text) == ["new destination"])
}

@MainActor @Test func unavailableStorageKeepsTheDraftAndRefusesToStartAWrite() throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    // Occupy the directory path with an ordinary file to force a real filesystem error.
    try Data().write(to: f.directory)
    f.store.setDraft("  keep me\n", for: chatBot, in: f.connection)
    #expect(f.store.submit("  keep me\n", to: chatBot, in: f.connection) == nil)
    #expect(f.store.journalProblem != nil && f.store.chats["a"]?.draft == "  keep me\n")
    #expect(f.store.hasConfirmedSendFailure(for: chatBot, in: f.connection))
    try FileManager.default.removeItem(at: f.directory)
    f.store.retryChatStorage(in: f.connection)
    #expect(f.store.journalProblem == nil)
    #expect(MobileStore(api: api, journalDirectory: f.directory).chats["a"]?.draft == "  keep me\n")
}

@MainActor @Test func aJournalFailureKeepsItsBadgeThroughPollsUntilDismissedOrResolved() throws {
    let failed = HistoryPage.Item(id: 16, kind: "task", state: "not_sent", text: "question", atMs: 16, detail: "The agent never started.")
    let stale = HistoryPage.Item(id: 16, kind: "task", state: "pending", text: "question", atMs: 16)
    let sent = HistoryPage.Item(id: 16, kind: "task", state: "sent", text: "question", atMs: 16)
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    chat.apply(.init(items: [failed], before: nil))
    #expect(chat.hasConfirmedSendFailure)
    #expect(chat.lines.first?.delivery?.label == "Message wasn’t sent. The agent never started.")
    chat.apply(.init(items: [stale], before: nil))
    #expect(chat.hasConfirmedSendFailure)
    let dismissed = chat.dismissSendFailure("h16")
    #expect(dismissed)
    #expect(!chat.hasConfirmedSendFailure && chat.lines.first?.delivery?.isConfirmedFailure == true)

    let saved = try JSONEncoder().encode(ChatJournal.Saved(chat))
    var restored = try JSONDecoder().decode(ChatJournal.Saved.self, from: saved).restored()
    restored.apply(.init(items: [failed], before: nil))
    #expect(!restored.hasConfirmedSendFailure && restored.lines.first?.delivery?.isConfirmedFailure == true)
    chat.apply(.init(items: [sent], before: nil))
    #expect(!chat.hasConfirmedSendFailure && chat.lines.first?.delivery == nil)
    #expect(!MessageDelivery.uncertain("The connection dropped.").isConfirmedFailure)
    #expect(!MessageDelivery.failed(MessageDelivery.recoveredDraft).isConfirmedFailure)
}

@MainActor @Test func aLateSendRefusalCannotBadgeTheSameBotIDInAnotherPairing() async throws {
    let f = ChatFixture()
    let firstAPI = try #require(f.store.api)
    let secondAPI = WorkspaceAPI(base: firstAPI.base, token: "replacement-fixture", session: firstAPI.session)
    let roster = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(f.workspace.utf8))
    let write = try #require(f.store.submit("first pairing", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    let pending = try await f.next("/api/agents/t1/1/messages")
    f.store.activate(secondAPI, workspace: roster)
    pending.finish(#"{"error":"Agent never started","outcome":"not_sent","task_id":17}"#, status: 409)
    await write.value
    #expect(!f.store.hasConfirmedSendFailure(for: chatBot, in: f.connection))
    #expect(!f.store.hasConfirmedSendFailure(for: chatBot, in: f.store.connectionID))

    f.store.activate(firstAPI, workspace: roster)
    let connection = f.store.connectionID
    #expect(f.store.hasConfirmedSendFailure(for: chatBot, in: connection))
    let failure = try #require(f.store.chats["a"]?.outbox.first?.id)
    f.store.dismissSendFailure(failure, for: chatBot, in: f.connection)
    #expect(f.store.hasConfirmedSendFailure(for: chatBot, in: connection))
    f.store.dismissSendFailure(failure, for: chatBot, in: connection)
    #expect(!f.store.hasConfirmedSendFailure(for: chatBot, in: connection))
}

@MainActor @Test func unreadableJournalIsPreservedUntilBothDraftsCanBeRecovered() throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    f.store.setDraft("old draft", for: chatBot, in: f.connection)
    let file = ChatJournal.file(for: api, directory: f.directory)
    let original = try Data(contentsOf: file)
    let unreadable = Data([0xff])
    try unreadable.write(to: file)
    let locked = MobileStore(api: api, journalDirectory: f.directory)
    #expect(locked.journalProblem != nil)
    locked.setDraft("new draft", for: chatBot, in: locked.connectionID)
    #expect(locked.submit("choice reply", to: chatBot, in: locked.connectionID) == nil)
    #expect(try Data(contentsOf: file) == unreadable)
    try original.write(to: file)
    locked.retryChatStorage(in: locked.connectionID)
    #expect(locked.journalProblem == nil)
    let reopened = MobileStore(api: api, journalDirectory: f.directory)
    #expect(reopened.chats["a"]?.draft == "new draft")
    #expect(reopened.chats["a"]?.outbox.map(\.text) == ["old draft", "choice reply"])
}

@MainActor @Test func botListDestinationCanRenderTheFirstChatWithoutAnotherRosterRequest() async throws {
    let f = ChatFixture()
    let list = Task { await f.store.refresh(in: f.connection) }
    try await f.next("/api/bots").finish(#"{"bots":[]}"#)
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/approvals").finish(#"{"pending":[]}"#)
    try await f.next("/api/bots/history").finish(f.emptyFeed)
    try await f.next("/api/app/layout").finish("{}", status: 404)
    try await f.next("/api/browser-box/bot").finish("{}")
    try await f.next("/api/fleet/todos").finish("{}")
    try await f.next("/api/email-drafts/pending").finish(#"{"drafts":[]}"#)
    await list.value
    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    await open.value
    #expect(f.store.chats["a"]?.lines.last?.id == "h10")
}

@MainActor @Test func switchingPairingsWhileTheNewDirectoryIsHeldIsolatesBothChats() async throws {
    let old = ChatFixture(), new = ChatFixture()
    let store = old.store
    let oldAPI = try #require(store.api)
    let newAPI = try #require(new.store.api)
    let directory = #"{"bots":[{"id":"a","name":"Alpha","agent_name":"alpha-shared","main":true,"template":"codex","model":"","instructions":"","projects":[],"unread":1,"read_through":0}],"main":"a"}"#
    let oldRoster = old.workspace.replacingOccurrences(of: "alpha", with: "alpha-shared")
    let newRoster = new.workspace.replacingOccurrences(of: "alpha", with: "renamed-shared")
    let helpers = #"{"core":"c","parent":{"address":"t1","created_ms":1},"helpers":[]}"#

    func refreshHoldingDirectory(_ fixture: ChatFixture, _ roster: String, in connection: UUID) async throws -> (Task<Void, Never>, ChatRequests) {
        let refresh = Task { await store.refresh(in: connection) }
        let held = try await fixture.next("/api/bots")
        try await fixture.next("/api/workspace").finish(roster)
        try await fixture.next("/api/approvals").finish(#"{"pending":[]}"#)
        try await fixture.next("/api/bots/history").finish(fixture.emptyFeed)
        try await fixture.next("/api/app/layout").finish(#"{"layout":{"pinned":["a"]}}"#)
        try await fixture.next("/api/browser-box/bot").finish(#"{"bot":"a"}"#)
        try await fixture.next("/api/fleet/todos").finish("{}")
        try await fixture.next("/api/email-drafts/pending").finish(#"{"drafts":[]}"#)
        try await fixture.next("/api/vault/requests").finish("[]")
        return (refresh, held)
    }

    let (oldRefresh, oldDirectory) = try await refreshHoldingDirectory(old, oldRoster, in: old.connection)
    oldDirectory.finish(directory)
    try await old.next("/api/agents/t1/1/helpers").finish(helpers)
    await oldRefresh.value
    let bot = try #require(store.bots.first)
    let oldRoute = BotRoute.bot(bot.id, connection: old.connection)
    let oldView = try #require(oldRoute.chat(in: store))
    store.folds = ["old section": true]
    #expect(store.mainBot == "a" && store.browserBot == "a" && store.helperLists["a"] != nil && store.layout != nil)

    let open = Task { await store.loadChat(bot, in: old.connection) }
    try await old.next("/api/history/c/t1/1").finish(old.oldPage)
    await open.value
    let queued = try #require(store.submit("queued on old", to: bot, in: old.connection))
    try await old.next("/api/workspace").finish(oldRoster)
    try await old.next("/api/history/c/t1/1").finish(old.oldPage)
    try await old.next("/api/agents/t1/1/messages").finish(#"{"task_id":41}"#, status: 202)
    await queued.value
    let item = try #require(store.outstandingReceipts["a"]?.first)
    let lookup = Task { await store.refreshReceipt(item, for: "a", in: old.connection) }
    let oldReceipt = try await old.next("/api/history/c/t1/1")
    let sending = try #require(store.submit("old POST", to: bot, in: old.connection))
    try await old.next("/api/workspace").finish(oldRoster)
    try await old.next("/api/history/c/t1/1").finish(old.oldPage)
    let oldPost = try await old.next("/api/agents/t1/1/messages")
    let mark = Task { await store.markRead(bot, in: old.connection) }
    let oldMarkLookup = try await old.next("/api/bots/history")
    store.setDraft("keep old draft", for: bot, in: old.connection)
    let (delayedRefresh, delayedDirectory) = try await refreshHoldingDirectory(old, oldRoster, in: old.connection)

    let previousVisit = MobileStore(api: newAPI, journalDirectory: old.directory)
    previousVisit.setDraft("new workspace draft", for: bot, in: previousVisit.connectionID)
    let newJournal = ChatJournal.file(for: newAPI, directory: old.directory)
    let journalData = try Data(contentsOf: newJournal)
    try Data([0xff]).write(to: newJournal)
    let roster = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(newRoster.utf8))
    store.activate(newAPI, workspace: roster)
    let epoch = store.connectionID
    try journalData.write(to: newJournal)
    #expect(store.journalProblem != nil && store.chats.isEmpty)
    await ChatRequests.expectNoRequests(to: [old.host, new.host]) {
        await store.refresh(in: old.connection)
    }
    #expect(store.journalProblem != nil && store.chats.isEmpty && !store.refreshing)

    let (newRefresh, newDirectory) = try await refreshHoldingDirectory(new, newRoster, in: epoch)
    #expect(epoch != old.connection && oldRoute != BotRoute.bot(bot.id, connection: epoch))
    #expect(store.journalProblem == nil && store.chats["a"]?.draft == "new workspace draft")
    #expect(store.bots.isEmpty && store.mainBot == nil && store.browserBot == nil)
    #expect(store.helperLists.isEmpty && store.folds.isEmpty && store.layout == nil && store.health.lastSuccess == nil)

    func staleActions(reviewID: String) async throws {
        let stale = oldView.connection
        store.setDraft("stale edit", for: oldView.bot, in: stale)
        store.allowAnotherSend(reviewID, for: bot, in: stale)
        let write = store.submit("stale send", to: bot, in: stale)
        #expect(write == nil)
        await write?.value
        await store.answer("yes", to: .init(prompt: "Continue?", options: ["yes"]), from: bot, in: stale)
        await store.loadChat(bot, in: stale)
        await store.loadOlder(bot, in: stale)
        await store.refreshChatIdentity(bot, in: stale)
        await store.loadNotices(bot, in: stale)
        await store.acknowledgeWhileOpen(bot, through: 52, in: stale)
        await store.markRead(bot, in: stale)
        await store.markAllRead(in: stale)
        _ = await store.changeMission(bot, "run", in: stale)
        _ = await store.missionPage(bot, in: stale)
        _ = try await store.helperTranscript(chatSession, in: stale)
    }

    try await ChatRequests.expectNoRequests(to: [old.host, new.host]) {
        try await staleActions(reviewID: item.id)
        delayedDirectory.finish(directory)
        await delayedRefresh.value
        #expect(store.bots.isEmpty && store.mainBot == nil && store.health.lastSuccess == nil && store.refreshing)
        oldMarkLookup.finish(#"{"items":[{"id":52,"kind":"notice","text":"old","at_ms":52,"unread":true}],"more":false}"#)
        await mark.value
        oldReceipt.finish(#"{"items":[{"id":41,"kind":"task","state":"sent","text":"queued on old","at_ms":41}],"before":null}"#)
        await lookup.value
        oldPost.finish(#"{"task_id":42,"started":false,"status":"idle"}"#)
        await sending.value
    }
    #expect(store.chats["a"]?.draft == "new workspace draft" && store.chats["a"]?.outbox.isEmpty == true)
    let saved = try #require(MobileStore(api: oldAPI, journalDirectory: old.directory).chats["a"])
    #expect(saved.draft == "keep old draft" && saved.outbox.map(\.taskID) == [42])
    #expect(!saved.canSend("old POST") && saved.outbox.first?.needsReview == true)

    newDirectory.finish(directory)
    try await new.next("/api/agents/t1/1/helpers").finish(helpers)
    await newRefresh.value
    let current = try #require(store.bots.first)
    #expect(current == bot && store.mainBot == current.id)
    #expect(oldRoute.chat(in: store) == nil)
    #expect(BotRoute.bot(current.id, connection: epoch).chat(in: store)?.connection == epoch)
    let reopen = Task { await store.loadChat(current, in: epoch) }
    try await new.next("/api/history/c/t1/1").finish(new.oldPage)
    await reopen.value
    let notices = Task { await store.loadNotices(current, in: epoch) }
    try await new.next("/api/bots/history").finish(#"{"items":[{"id":52,"kind":"notice","text":"new","at_ms":52,"unread":true}],"more":false}"#)
    await notices.value
    let fresh = try #require(store.submit("new workspace draft", to: current, in: epoch))
    try await new.next("/api/workspace").finish(newRoster)
    try await new.next("/api/history/c/t1/1").finish(new.oldPage)
    try await new.next("/api/agents/t1/1/messages").finish(#"{"task_id":42,"started":false,"status":"idle"}"#)
    await fresh.value
    let uncertain = try #require(store.outstandingReceipts["a"]?.first)
    // Re-verifying the same endpoint and token preserves its open chat.
    store.activate(newAPI, workspace: roster)
    #expect(store.connectionID == epoch && store.chats["a"]?.loaded == true)
    try await ChatRequests.expectNoRequests(to: [old.host, new.host]) {
        try await staleActions(reviewID: uncertain.id)
    }
    #expect(store.chats["a"]?.draft == "new workspace draft" && store.chats["a"]?.canSend("new workspace draft") == false)
    #expect(store.chats["a"]?.acknowledgedThrough == 0 && store.bots.first?.unread == 1)
    let reconcile = Task { await store.refreshReceipt(uncertain, for: "a", in: epoch) }
    try await new.next("/api/history/c/t1/1").finish(#"{"items":[{"id":42,"kind":"task","state":"sent","text":"new workspace draft","at_ms":42}],"before":null}"#)
    await reconcile.value
    #expect(store.chats["a"]?.outbox.isEmpty == true && store.chats["a"]?.draft == "")

    store.activate(oldAPI, workspace: try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(oldRoster.utf8)))
    #expect(store.connectionID != oldView.connection && store.chats["a"]?.draft == "keep old draft")
    #expect(store.chats["a"]?.outbox == saved.outbox)
}

@MainActor @Test func rotatingOnlyThePairingTokenDuringSendPreflightCannotStartAPost() async throws {
    let f = ChatFixture()
    let original = try #require(f.store.api)
    let replacement = WorkspaceAPI(base: original.base, token: "replacement-fixture", session: original.session)
    f.store.setDraft("old preflight", for: chatBot, in: f.connection)
    let send = try #require(f.store.submit("old preflight", to: chatBot, in: f.connection))
    let held = try await f.next("/api/workspace")
    let roster = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(f.workspace.utf8))
    f.store.activate(replacement, workspace: roster)
    #expect(f.store.connectionID != f.connection)
    await ChatRequests.expectNoRequests(to: [f.host]) {
        held.finish(f.workspace)
        await send.value
    }
    #expect(f.store.chats.isEmpty)
    let old = try #require(MobileStore(api: original, journalDirectory: f.directory).chats["a"])
    #expect(old.draft == "old preflight" && old.outbox.first?.delivery.isFailure == true && old.canSend(old.draft))
}

@MainActor @Test func chatApplyUpdatesExistingUserLineWithAnswerIDAndResolvesEntryIDs() throws {
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    chat.outbox.append(MobileStore.Chat.Outgoing(
        id: "local-11", text: "Local question", atMs: 11, draftRevision: 1,
        delivery: .accepted, session: chatSession, taskID: 11, baseline: 10
    ))
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "First question", atMs: 10)
    ], before: 10))

    #expect(chat.entryID(forJournalID: 10) == "h10")
    #expect(chat.entryID(forJournalID: 11) == "local-11")
    #expect(chat.lines.first(where: { $0.journalID == 10 })?.answerID == nil)

    // A later poll brings answer_id for both the normal history task and the locally-sent bubble.
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "First question", atMs: 10, answerId: 12),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Local question", atMs: 11, answerId: 13),
        HistoryPage.Item(id: 12, kind: "reply", state: "sent", text: "First answer", atMs: 12, replyToId: 10, replyToExcerpt: "First question"),
        HistoryPage.Item(id: 13, kind: "reply", state: "sent", text: "Second answer", atMs: 13, replyToId: 11, replyToExcerpt: "Local question")
    ], before: 10))

    let first = try #require(chat.lines.first(where: { $0.journalID == 10 }))
    let local = try #require(chat.lines.first(where: { $0.journalID == 11 }))
    #expect(first.answerID == 12)
    #expect(local.displayID == "local-11" && local.answerID == 13)
    #expect(chat.entryID(forJournalID: 10) == "h10")
    #expect(chat.entryID(forJournalID: 11) == "local-11")
    #expect(chat.entryID(forJournalID: 12) == "h12")
    #expect(chat.entryID(forJournalID: 13) == "h13")
    #expect(chat.entryID(forJournalID: 999) == nil)
}

@MainActor @Test func deadCoreReceiptTerminatesAfterFinalHistoryCheck() async throws {
    let f = ChatFixture()
    try await f.open()
    let write = try #require(f.store.submit("queued on old core", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":21}"#, status: 202)
    await write.value
    #expect(f.store.outstandingReceipts["a"]?.map(\.taskID) == [21])

    // Workspace core rotates to "c2", proving session (c, t1, 1) is dead.
    let api = try #require(f.store.api)
    let rotated = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c2","agents":[],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: rotated)
    #expect(MobileStore.isSessionDead(chatSession, in: f.store.workspace))

    let track = Task { await f.store.trackReceipts(in: f.connection) }
    let firstCheck = try await f.next("/api/history/c/t1/1")
    #expect(firstCheck.request.url?.query == "before=22&markup=0")
    firstCheck.finish(#"{"items":[{"id":21,"kind":"task","state":"pending","text":"queued on old core","at_ms":21}],"before":null}"#)

    let finalCheck = try await f.next("/api/history/c/t1/1")
    #expect(finalCheck.request.url?.query == "before=22&markup=0")
    finalCheck.finish(#"{"items":[{"id":21,"kind":"task","state":"pending","text":"queued on old core","at_ms":21}],"before":null}"#)

    await track.value
    #expect(f.store.outstandingReceipts.isEmpty)
    #expect(f.store.chats["a"]?.outbox.count == 1)
    #expect(f.store.chats["a"]?.outbox.first?.delivery.isFailure == true)
    #expect(f.store.chats["a"]?.outbox.first?.tracksReceipt == false)
    #expect(f.store.chats["a"]?.lines.contains(where: { $0.text == "queued on old core" && $0.delivery?.isFailure == true }) == true)
    let reloaded = MobileStore(api: api, journalDirectory: f.directory)
    #expect(reloaded.outstandingReceipts.isEmpty)
    #expect(reloaded.chats["a"]?.outbox.count == 1)
    #expect(reloaded.chats["a"]?.outbox.first?.delivery.isFailure == true)
    #expect(reloaded.chats["a"]?.lines.contains(where: { $0.text == "queued on old core" && $0.delivery?.isFailure == true }) == true)
}

@MainActor @Test func deadSessionReceiptSettlesIfFinalHistoryCheckReturnsSent() async throws {
    let f = ChatFixture()
    try await f.open()
    let write = try #require(f.store.submit("last gasp", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":31}"#, status: 202)
    await write.value
    let item = try #require(f.store.outstandingReceipts["a"]?.first)

    // Same core "c", but agent t1 is finished (session no longer live).
    let api = try #require(f.store.api)
    let finished = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"finished","created_ms":1}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: finished)
    #expect(MobileStore.isSessionDead(chatSession, in: f.store.workspace))

    let check = Task { await f.store.refreshReceipt(item, for: "a", in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(#"{"items":[{"id":31,"kind":"task","state":"pending","text":"last gasp","at_ms":31}],"before":null}"#)
    try await f.next("/api/history/c/t1/1").finish(#"{"items":[{"id":31,"kind":"task","state":"sent","text":"last gasp","at_ms":31}],"before":null}"#)
    let keepTracking = await check.value

    #expect(!keepTracking)
    #expect(f.store.outstandingReceipts.isEmpty)
    #expect(f.store.chats["a"]?.outbox.isEmpty == true)
    #expect(f.store.chats["a"]?.lines.contains(where: { $0.journalID == 31 && $0.text == "last gasp" && $0.delivery == nil }) == true)
}

@Test func awaitingAnswerExcludesPreMigrationUserMessagesBeforeLatestBotReply() throws {
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    let page = try WorkspaceAPI.decoder.decode(HistoryPage.self, from: Data(#"""
    {"items":[
        {"id":1,"kind":"task","state":"sent","text":"Old pre-migration question","at_ms":1000},
        {"id":2,"kind":"reply","state":"saved","text":"Old pre-migration reply without reply_to","at_ms":2000},
        {"id":3,"kind":"task","state":"sent","text":"New unanswered question","at_ms":3000}
    ],"before":null}
    """#.utf8))
    chat.apply(page)
    let awaiting = chat.awaitingAnswerEntryIDs()
    #expect(!awaiting.contains("h1"))
    #expect(awaiting.contains("h3"))
}

@MainActor @Test func burstHoldMergesTwoMessagesIntoOneServerDispatch() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.burstQuiet = .milliseconds(80)

    f.store.setDraft("first", for: chatBot, in: f.connection)
    #expect(f.store.submit("first", to: chatBot, in: f.connection) == nil)
    #expect(f.store.heldBursts["a"]?.lines == ["first"])
    #expect(f.store.chats["a"]?.draft == "")

    f.store.setDraft("second", for: chatBot, in: f.connection)
    #expect(f.store.submit("second", to: chatBot, in: f.connection) == nil)
    #expect(f.store.heldBursts["a"]?.lines == ["first", "second"])
    #expect(f.store.heldBursts["a"]?.isComposingFollowUp == false)

    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    let post = try await f.next("/api/agents/t1/1/messages")
    #expect(post.jsonBody()?["text"] as? String == "first\nsecond")
    post.finish(#"{"task_id":40,"started":true}"#)

    #expect(f.store.heldBursts["a"] == nil)
    try await ChatRequests.expectNoRequests(to: [f.host]) {
        try await Task.sleep(for: .milliseconds(120))
    }
    #expect(f.store.chats["a"]?.outbox.count == 1)
    #expect(f.store.chats["a"]?.outbox.first?.text == "first\nsecond")
}

@MainActor @Test func burstHoldTypingInComposerExtendsHoldPastBurstQuietUntilTypingQuiet() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.burstQuiet = .milliseconds(60)
    f.store.burstTypingQuiet = .milliseconds(240)

    f.store.submit("first", to: chatBot, in: f.connection)
    f.store.noteComposerTyping(for: chatBot.id, hasDraft: true)
    #expect(f.store.heldBursts["a"]?.isComposingFollowUp == true)

    try await ChatRequests.expectNoRequests(to: [f.host]) {
        try await Task.sleep(for: .milliseconds(120))
        #expect(f.store.heldBursts["a"] != nil)
    }

    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    let post = try await f.next("/api/agents/t1/1/messages")
    #expect(post.jsonBody()?["text"] as? String == "first")
    post.finish(#"{"task_id":41,"started":true}"#)
    #expect(f.store.heldBursts["a"] == nil)
}

@MainActor @Test func flushHeldBurstSendsImmediatelyAndCancelHeldBurstSendsNothingAndReturnsText() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.burstQuiet = .seconds(30)

    try await ChatRequests.expectNoRequests(to: [f.host]) {
        f.store.submit("draft one", to: chatBot, in: f.connection)
        f.store.submit("draft two", to: chatBot, in: f.connection)
        let cancelled = f.store.cancelHeldBurst(for: chatBot.id)
        #expect(cancelled == "draft one\ndraft two")
        #expect(f.store.heldBursts["a"] == nil)
        try await Task.sleep(for: .milliseconds(30))
    }
    #expect(f.store.chats["a"]?.outbox.isEmpty == true)

    f.store.submit("send now", to: chatBot, in: f.connection)
    #expect(f.store.heldBursts["a"]?.lines == ["send now"])
    let write = try #require(f.store.flushHeldBurst(for: chatBot.id))
    #expect(f.store.heldBursts["a"] == nil)

    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(f.oldPage)
    let post = try await f.next("/api/agents/t1/1/messages")
    #expect(post.jsonBody()?["text"] as? String == "send now")
    post.finish(#"{"task_id":42,"started":true}"#)
    await write.value
    #expect(f.store.chats["a"]?.outbox.first?.text == "send now")
}

@MainActor @Test func flushHeldBurstRestoresDraftWhenConnectionChangesBeforeFlush() async throws {
    let f = ChatFixture()
    try await f.open()
    f.store.burstQuiet = .seconds(30)

    try await ChatRequests.expectNoRequests(to: [f.host]) {
        f.store.submit("held line 1", to: chatBot, in: f.connection)
        f.store.submit("held line 2", to: chatBot, in: f.connection)
        f.store.setDraft("follow-up typing", for: chatBot, in: f.connection)
        f.store.rotateConnectionIDForTesting()

        let task = f.store.flushHeldBurst(for: chatBot.id)
        #expect(task == nil)
        #expect(f.store.heldBursts["a"] == nil)
        #expect(f.store.chats["a"]?.draft == "held line 1\nheld line 2\nfollow-up typing")
        #expect(f.store.chats["a"]?.outbox.isEmpty == true)
    }
}

@MainActor @Test func stopInterruptsWorkingBotAndRefreshesWorkspace() async throws {
    let f = ChatFixture()
    let workingWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"working"}}],"templates":[]}"#
    let idleWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"idle"}}],"templates":[]}"#

    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    try await f.next("/api/history/c/t1/1").finish(f.emptyFeed)
    await open.value

    let stopTask = Task { await f.store.stop(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    let interrupt = try await f.next("/api/agents/t1/1/interrupt")
    #expect(f.store.isBotWorking(chatBot, in: f.connection) == true)
    #expect(f.store.isStopping(chatBot) == true)
    interrupt.finish(#"{"outcome":"stopped"}"#)

    try await f.next("/api/workspace").finish(idleWorkspace)
    await stopTask.value

    #expect(f.store.isStopping(chatBot) == false)
    #expect(f.store.isBotWorking(chatBot, in: f.connection) == false)
    #expect(f.store.chats[chatBot.id]?.problem == nil)
}

@MainActor @Test func stopStillWorkingSurfacesProblemText() async throws {
    let f = ChatFixture()
    let workingWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"working"}}],"templates":[]}"#

    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    try await f.next("/api/history/c/t1/1").finish(f.emptyFeed)
    await open.value

    let stopTask = Task { await f.store.stop(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    try await f.next("/api/agents/t1/1/interrupt").finish(#"{"outcome":"still_working"}"#)
    try await f.next("/api/workspace").finish(workingWorkspace)
    await stopTask.value

    #expect(f.store.isStopping(chatBot) == false)
    #expect(f.store.isBotWorking(chatBot, in: f.connection) == true)
    #expect(f.store.chats[chatBot.id]?.problem == "Alpha is still working.")

    // Routine transcript polls must preserve the stop failure notice while the bot is still working.
    let poll = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(f.emptyFeed)
    await poll.value
    #expect(f.store.chats[chatBot.id]?.problem == "Alpha is still working.")

    // Once the bot is no longer working, a routine poll clears the notice.
    let idleWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"idle"}}],"templates":[]}"#
    let secondStop = Task { await f.store.stop(chatBot, in: f.connection) }
    try await f.next("/api/agents/t1/1/interrupt").finish(#"{"outcome":"still_working"}"#)
    try await f.next("/api/workspace").finish(idleWorkspace)
    await secondStop.value
    let idlePoll = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(f.emptyFeed)
    await idlePoll.value
    #expect(f.store.chats[chatBot.id]?.problem == nil)
}

@MainActor @Test func stopCancelsQueuedOutboxAndRestoresDraftWithoutPosting() async throws {
    let f = ChatFixture()
    let workingWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"working"}}],"templates":[]}"#
    let idleWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"idle"}}],"templates":[]}"#

    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    try await f.next("/api/history/c/t1/1").finish(f.emptyFeed)
    await open.value

    let write = try #require(f.store.submit("queued follow-up", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(workingWorkspace)
    #expect(f.store.chats[chatBot.id]?.outbox.count == 1)

    let stopTask = Task { await f.store.stop(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    let interrupt = try await f.next("/api/agents/t1/1/interrupt")
    #expect(f.store.chats[chatBot.id]?.outbox.isEmpty == true)
    #expect(f.store.chats[chatBot.id]?.draft == "queued follow-up")
    interrupt.finish(#"{"outcome":"stopped"}"#)

    let refresh = try await f.next("/api/workspace")
    #expect(refresh.request.url?.query?.contains("codejobs=true") == true)
    refresh.finish(idleWorkspace)

    await stopTask.value
    await write.value

    try await ChatRequests.expectNoRequests(to: [f.host]) {
        try await Task.sleep(for: .milliseconds(50))
    }
    #expect(f.store.chats[chatBot.id]?.outbox.isEmpty == true)
    #expect(f.store.chats[chatBot.id]?.draft == "queued follow-up")
    #expect(f.store.isBotWorking(chatBot, in: f.connection) == false)
}

@MainActor @Test func stopIgnoresStaleInFlightBackgroundRefresh() async throws {
    let f = ChatFixture()
    let workingWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"working"}}],"templates":[]}"#
    let idleWorkspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"idle"}}],"templates":[]}"#

    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    try await f.next("/api/history/c/t1/1").finish(f.emptyFeed)
    await open.value

    // Start an older background refresh while the bot is working, holding /api/app/layout so it commits after stop.
    let bgRefresh = Task { await f.store.refresh(in: f.connection) }
    try await f.next("/api/bots").finish(#"{"main":"alpha","bots":[{"id":"a","name":"Alpha","agent_name":"alpha","main":true,"template":"","model":"","instructions":"","projects":[],"unread":0,"read_through":0}]}"#)
    try await f.next("/api/approvals").finish(#"{"pending":[]}"#)
    try await f.next("/api/bots/history").finish(f.emptyFeed)
    let bgWorkspace = try await f.next("/api/workspace")
    let bgLayout = try await f.next("/api/app/layout")
    try await f.next("/api/browser-box/bot").finish(#"{"bot":null}"#)
    try await f.next("/api/fleet/todos").finish("{}")
    try await f.next("/api/email-drafts/pending").finish(#"{"drafts":[]}"#)
    try await f.next("/api/vault/requests").finish("[]")
    bgWorkspace.finish(workingWorkspace)

    let stopTask = Task { await f.store.stop(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(workingWorkspace)
    try await f.next("/api/agents/t1/1/interrupt").finish(#"{"outcome":"stopped"}"#)
    try await f.next("/api/workspace").finish(idleWorkspace)
    await stopTask.value
    #expect(f.store.isBotWorking(chatBot, in: f.connection) == false)

    bgLayout.finish(#"{}"#)
    try await f.next("/api/agents/t1/1/helpers").finish(#"{"helpers":[]}"#)
    await bgRefresh.value
    #expect(f.store.isBotWorking(chatBot, in: f.connection) == false)
}

@MainActor @Test func rapidChoiceTapsSendStrictlyOneReplyEvenWithBurstHoldEnabled() async throws {
    let f = ChatFixture()
    f.store.burstQuiet = .seconds(5)
    let choicePage = """
    {"items":[{"id":20,"kind":"reply","state":"sent","text":"Ready to roll out?\\n\\n```choices\\nHow should we roll out Academy?\\n- Build 3 tracks now\\n- Wait for references\\nrecommended: Build 3 tracks now\\n```","at_ms":20}],"before":null}
    """
    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    await open.value

    let line = try #require(f.store.chats[chatBot.id]?.lines.first(where: { $0.id == "h20" }))
    let choices = try #require(line.choices)
    #expect(choices.prompt == "How should we roll out Academy?")
    #expect(choices.recommended == "Build 3 tracks now")
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .open(error: nil))

    // Rapid duplicate taps (same option and alternate option) before any network I/O finishes.
    let firstWrite = try #require(f.store.submitChoice("Build 3 tracks now", to: choices, on: line.id, from: chatBot, in: f.connection))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .submitting(option: "Build 3 tracks now"))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20").isInteractive == false)
    #expect(f.store.heldBursts[chatBot.id] == nil, "choice taps bypass the 5-second burst hold")

    #expect(f.store.submitChoice("Build 3 tracks now", to: choices, on: line.id, from: chatBot, in: f.connection) == nil)
    #expect(f.store.submitChoice("Build 3 tracks now", to: choices, on: line.id, from: chatBot, in: f.connection) == nil)
    #expect(f.store.submitChoice("Wait for references", to: choices, on: line.id, from: chatBot, in: f.connection) == nil)
    #expect(f.store.chats[chatBot.id]?.outbox.count == 1)

    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    let post = try await f.next("/api/agents/t1/1/messages")
    let sentText = try #require(post.jsonBody()?["text"] as? String)
    #expect(sentText == "In reply to “Alpha: How should we roll out Academy?”\nBuild 3 tracks now")
    post.finish(#"{"task_id":21,"started":true}"#)
    await firstWrite.value

    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Build 3 tracks now"))
    try await ChatRequests.expectNoRequests(to: [f.host]) {
        #expect(f.store.submitChoice("Build 3 tracks now", to: choices, on: line.id, from: chatBot, in: f.connection) == nil)
        #expect(f.store.submitChoice("Wait for references", to: choices, on: line.id, from: chatBot, in: f.connection) == nil)
    }
}

@MainActor @Test func historyAndNoticeRefreshesNeverReopenAnAnsweredChoiceCard() async throws {
    let f = ChatFixture()
    let choicePage = """
    {"items":[{"id":20,"kind":"reply","state":"sent","text":"```choices\\nShip release?\\n- Ship now\\n- Hold\\n```","at_ms":20}],"before":null}
    """
    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    await open.value

    let choices = try #require(f.store.chats[chatBot.id]?.lines.first?.choices)
    let write = try #require(f.store.submitChoice("Ship now", to: choices, on: "h20", from: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":21,"queued":true}"#, status: 202)
    await write.value
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Ship now"))

    // Stale history poll (without task 21 yet) and stale server card feed still saying "open" must NOT re-open the card.
    let staleHistory = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    await staleHistory.value
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Ship now"))

    let staleNotices = Task { await f.store.loadNotices(chatBot, in: f.connection) }
    try await f.next("/api/bots/history").finish("""
    {"items":[],"more":false,"cards":[{"id":99,"bot":"a","journal":20,"card":0,"state":"open","reason":"","asked_ms":20}]}
    """)
    await staleNotices.value
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Ship now"))
    #expect(f.store.submitChoice("Hold", to: choices, on: "h20", from: chatBot, in: f.connection) == nil)

    // Persists across restart even before the server confirms task 21.
    let api = try #require(f.store.api)
    let restored = MobileStore(api: api, journalDirectory: f.directory)
    #expect(restored.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Ship now"))

    // Separate chat loaded from history with a prior answer (including legacy recommended: quote) also renders closed.
    var historyChat = MobileStore.Chat()
    historyChat.select(chatSession)
    historyChat.apply(HistoryPage(items: [
        .init(id: 30, kind: "reply", state: "sent", text: "```choices\nRoll out Academy?\n- Build now\n- Wait\nrecommended: Build now\n```", atMs: 30),
        .init(id: 31, kind: "task", state: "sent", text: "In reply to “Alpha: Roll out Academy? recommended: Build now”\nBuild now", atMs: 31)
    ], before: nil))
    #expect(historyChat.choiceState(for: "h30") == .answered(option: "Build now"))
}

@MainActor @Test func failedChoiceSendRollsBackLockAndAllowsIntentionalRetry() async throws {
    let f = ChatFixture()
    let choicePage = """
    {"items":[{"id":20,"kind":"reply","state":"sent","text":"```choices\\nDeploy build?\\n- Deploy\\n- Cancel\\n```","at_ms":20}],"before":null}
    """
    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    await open.value

    let choices = try #require(f.store.chats[chatBot.id]?.lines.first?.choices)

    // 1) Preflight network/server error rolls back the lock and exposes the error.
    let firstAttempt = try #require(f.store.submitChoice("Deploy", to: choices, on: "h20", from: chatBot, in: f.connection))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .submitting(option: "Deploy"))
    #expect(f.store.submitChoice("Deploy", to: choices, on: "h20", from: chatBot, in: f.connection) == nil)
    try await f.next("/api/workspace").finish(#"{"error":"Server unavailable"}"#, status: 503)
    await firstAttempt.value

    guard case .open(let preflightError) = f.store.chats[chatBot.id]?.choiceState(for: "h20") else {
        Issue.record("Expected choice card to unlock after preflight error")
        return
    }
    #expect(preflightError?.isEmpty == false)

    // 2) Server POST refusal (not_sent) also rolls back cleanly for intentional retry.
    let secondAttempt = try #require(f.store.submitChoice("Deploy", to: choices, on: "h20", from: chatBot, in: f.connection))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .submitting(option: "Deploy"))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"error":"Agent busy","outcome":"not_sent","task_id":22}"#, status: 409)
    await secondAttempt.value

    guard case .open(let refusalError) = f.store.chats[chatBot.id]?.choiceState(for: "h20") else {
        Issue.record("Expected choice card to unlock after not_sent refusal")
        return
    }
    #expect(refusalError == "Agent busy")

    // 3) Intentional retry succeeds and permanently locks the card as answered.
    let retry = try #require(f.store.submitChoice("Cancel", to: choices, on: "h20", from: chatBot, in: f.connection))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .submitting(option: "Cancel"))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    let post = try await f.next("/api/agents/t1/1/messages")
    #expect(post.jsonBody()?["text"] as? String == "In reply to “Alpha: Deploy build?”\nCancel")
    post.finish(#"{"task_id":23,"started":true}"#)
    await retry.value
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Cancel"))
}

@MainActor @Test func multiChoiceCardLocksOnSubmitAndLineViewEquatableTracksChoiceState() async throws {
    let raw = """
    Pick any:
    ```choices-multiple
    Which tracks?
    - Commercial
    - Narrative
    - Cinema
    recommended: Commercial
    ```
    """
    let (_, parsed) = Transcript.reply(raw)
    let choices = try #require(parsed)
    #expect(choices.isMultiple == true)
    #expect(choices.prompt == "Which tracks?")
    #expect(choices.recommended == nil)
    #expect(choices.options == ["Commercial", "Narrative", "Cinema"])

    let line = ChatLine(id: "h40", role: .bot, text: "Pick any:", atMs: 40, choices: choices)
    let openView = LineView(line: line, time: "07:05", choiceState: .open()) { _, _ in true }
    let submittingView = LineView(line: line, time: "07:05", choiceState: .submitting(option: "Commercial, Cinema")) { _, _ in true }
    let answeredView = LineView(line: line, time: "07:05", choiceState: .answered(option: "Commercial, Cinema")) { _, _ in true }
    #expect(openView != submittingView)
    #expect(submittingView != answeredView)
}

@MainActor @Test func staleFailedOutboxEntryNeverOverwritesSettledAnsweredChoiceAcrossRebuilds() {
    var chat = MobileStore.Chat()
    chat.select(chatSession)
    let promptItem = HistoryPage.Item(
        id: 20,
        kind: "reply",
        state: "sent",
        text: "```choices\nDeploy build?\n- Deploy\n- Cancel\n```",
        atMs: 20
    )
    chat.apply(HistoryPage(items: [promptItem], before: nil))

    // Attempt 1 failed and stayed in the outbox; attempt 2 succeeded and is awaiting server "sent" settlement.
    let failedAttempt = MobileStore.Chat.Outgoing(
        id: "local-failed",
        text: "In reply to “Alpha: Deploy build?”\nDeploy",
        atMs: 21,
        draftRevision: 0,
        delivery: .failed("Server unavailable"),
        session: chatSession,
        choiceLineID: "h20"
    )
    let retriedAttempt = MobileStore.Chat.Outgoing(
        id: "local-retry",
        text: "In reply to “Alpha: Deploy build?”\nCancel",
        atMs: 22,
        draftRevision: 0,
        delivery: .accepted,
        session: chatSession,
        taskID: 23,
        choiceLineID: "h20"
    )
    chat.choiceSubmissions["h20"] = MobileStore.Chat.ChoiceSubmission(option: "Cancel", phase: .answered, outboxID: "local-retry")
    chat.outbox = [failedAttempt, retriedAttempt]
    chat.rebuild()
    #expect(chat.choiceState(for: "h20") == .answered(option: "Cancel"))

    // Server confirms retried task 23 as "sent": settles submission with outboxID == nil and prunes stale failed outbox entry.
    let sentRow = HistoryPage.Item(
        id: 23,
        kind: "task",
        state: "sent",
        text: "In reply to “Alpha: Deploy build?”\nCancel",
        atMs: 23
    )
    chat.apply(HistoryPage(items: [promptItem, sentRow], before: nil))
    #expect(chat.choiceState(for: "h20") == .answered(option: "Cancel"))
    #expect(chat.choiceSubmissions["h20"] == MobileStore.Chat.ChoiceSubmission(option: "Cancel", phase: .answered, outboxID: nil, error: nil))
    #expect(chat.outbox.isEmpty)

    // Even if a stale failed or uncertain outbox entry for the same choiceLineID is still present across subsequent rebuild() calls,
    // applyChoiceDelivery must never overwrite the settled .answered submission.
    let staleUncertain = MobileStore.Chat.Outgoing(
        id: "local-uncertain",
        text: "In reply to “Alpha: Deploy build?”\nDeploy",
        atMs: 21,
        draftRevision: 0,
        delivery: .uncertain("Connection lost"),
        session: chatSession,
        choiceLineID: "h20"
    )
    chat.outbox = [failedAttempt, staleUncertain]
    chat.rebuild()
    chat.rebuild()
    #expect(chat.choiceState(for: "h20") == .answered(option: "Cancel"))
    #expect(chat.choiceSubmissions["h20"] == MobileStore.Chat.ChoiceSubmission(option: "Cancel", phase: .answered, outboxID: nil, error: nil))
    #expect(chat.choiceErrors["h20"] == nil)
}

@MainActor @Test func disconnectedOrUnconfiguredChoiceSubmitRejectsSynchronouslyAndRemainsRetryable() async throws {
    let choices = ChatLine.Choices(prompt: "Ship release?", options: ["Ship now", "Hold"], recommended: "Ship now")

    // 1) Unconfigured store (api == nil) rejects synchronously without mutating chat state.
    let suite = "SwarmHubTests.UnconfiguredChoice.\(UUID().uuidString)"
    let defaults = try #require(UserDefaults(suiteName: suite))
    defer { defaults.removePersistentDomain(forName: suite) }
    let journalDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let unconfigured = MobileStore(defaults: defaults, api: nil, journalDirectory: journalDir)
    #expect(!unconfigured.connected)
    #expect(unconfigured.submitChoice("Ship now", to: choices, on: "h20", from: chatBot, in: unconfigured.connectionID) == nil)
    #expect(unconfigured.chats[chatBot.id] == nil)

    // 2) Disconnected / stale connection on an open choice card returns nil and leaves the card open & retryable.
    let f = ChatFixture()
    let choicePage = """
    {"items":[{"id":20,"kind":"reply","state":"sent","text":"```choices\\nShip release?\\n- Ship now\\n- Hold\\n```","at_ms":20}],"before":null}
    """
    let open = Task { await f.store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    await open.value

    let loadedChoices = try #require(f.store.chats[chatBot.id]?.lines.first?.choices)
    f.store.rotateConnectionIDForTesting()
    try await ChatRequests.expectNoRequests(to: [f.host]) {
        #expect(f.store.submitChoice("Ship now", to: loadedChoices, on: "h20", from: chatBot, in: f.connection) == nil)
    }
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .open(error: nil))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20").isInteractive == true)
    #expect(f.store.chats[chatBot.id]?.outbox.isEmpty == true)

    // Once retried on the active connection, the same open card submits normally.
    let retry = try #require(f.store.submitChoice("Ship now", to: loadedChoices, on: "h20", from: chatBot, in: f.store.connectionID))
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .submitting(option: "Ship now"))
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(choicePage)
    try await f.next("/api/agents/t1/1/messages").finish(#"{"task_id":21,"started":true}"#)
    await retry.value
    #expect(f.store.chats[chatBot.id]?.choiceState(for: "h20") == .answered(option: "Ship now"))
}

@MainActor @Test func botQueueLostUploadReceiptSurvivesRestartAndReconnect() async throws {
    let f = ChatFixture()
    f.store.bots = [chatBot]
    f.store.burstQuiet = .seconds(30)
    let photo = TaskAttachment(name: "snap.jpg", mime: "image/jpeg", data: Data([1, 2, 3]))
    f.store.setDraft("photo", attachments: [photo], for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("photo", attachments: [photo], to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(#"{"core":"c","bot_message_queue":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"working"}}],"templates":[]}"#)
    let post = try await f.next("/api/bots/a/messages/with-files")
    let id = try #require(f.store.chats["a"]?.outbox.first?.id)
    post.loseResponse()
    await write.value
    let api = try #require(f.store.api)
    let reopened = MobileStore(api: api, journalDirectory: f.directory)
    let lost = try #require(reopened.outstandingReceipts["a"]?.first)
    #expect(lost.id == id && lost.attachments == [photo])
    #expect(reopened.chats["a"]?.draftAttachments == [photo])
    let lookup = Task { await reopened.refreshReceipt(lost, for: "a", in: reopened.connectionID) }
    try await f.next("/api/bots/a/messages/by-client/" + id).finish(#"{"queued":true,"task_id":41}"#, status: 202)
    try await f.next("/api/bots/a/messages/41").loseResponse()
    #expect(await lookup.value)
    let retry = Task { await reopened.refreshReceipt(lost, for: "a", in: reopened.connectionID) }
    try await f.next("/api/bots/a/messages/41").finish(#"{"id":41,"kind":"task","state":"pending","text":"photo","at_ms":10}"#)
    #expect(await retry.value)
    let accepted = MobileStore(api: api, journalDirectory: f.directory)
    let item = try #require(accepted.outstandingReceipts["a"]?.first)
    #expect(item.taskID == 41 && item.delivery == .queued)
    #expect(accepted.chats["a"]?.draft == "")
    let cancel = Task { await accepted.cancelQueuedMessage(item, for: chatBot, in: accepted.connectionID) }
    try await f.next("/api/bots/a/messages/41/cancel").finish(#"{"cancelled":true}"#)
    try await f.next("/api/bots/a/messages/41").finish(#"{"id":41,"kind":"task","state":"not_sent","detail":"Cancelled","text":"photo","at_ms":10}"#)
    await cancel.value
    #expect(accepted.outstandingReceipts.isEmpty)
    #expect(accepted.chats["a"]?.outbox.first?.delivery == .failed("Cancelled"))
}

@MainActor @Test func botQueueAcceptsBusyFollowupOnNewModelAndDeduplicatesHistory() async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"c","bot_message_queue":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"blocked"}}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: workspace)
    f.store.burstQuiet = .seconds(30)
    for (offset, model) in ["one", "two"].enumerated() {
        let bot = Bot(id: "a", name: "Alpha", agentName: "alpha", main: false, template: "codex", model: model, instructions: "")
        let write = try #require(f.store.submit(model, to: bot, in: f.connection))
        let post = try await f.next("/api/bots/a/messages")
        let body = try #require(post.jsonBody())
        #expect(body["requested_model"] as? String == model)
        #expect(body["client_message_id"] as? String == f.store.chats["a"]?.outbox.last?.id)
        post.finish(#"{"task_id":\#(41 + offset),"queued":true}"#, status: 202)
        await write.value
    }
    let restored = MobileStore(api: api, journalDirectory: f.directory)
    #expect(restored.outstandingReceipts["a"]?.compactMap(\.taskID) == [41, 42])
    var chat = try #require(restored.chats["a"])
    chat.select(SessionRef(core: "new", address: "t2", createdMs: 2))
    chat.apply(HistoryPage(items: [.init(id: 41, kind: "task", state: "sent", text: "one", atMs: 2)], before: nil))
    #expect(chat.lines.filter { $0.text == "one" }.count == 1)
    #expect(chat.outbox.compactMap(\.taskID) == [42])
}

@MainActor @Test(arguments: ["sent", "Delivery failed", "Cancelled before delivery."])
func botQueueSettlesLostReceiptAfterOfflineCompletion(_ outcome: String) async throws {
    let f = ChatFixture()
    f.store.bots = [chatBot]
    f.store.setDraft("offline", for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("offline", to: chatBot, in: f.connection))
    try await f.next("/api/workspace").finish(#"{"core":"c","bot_message_queue":true,"agents":[],"templates":[]}"#)
    try await f.next("/api/bots/a/messages").loseResponse()
    await write.value

    let api = try #require(f.store.api)
    let reopened = MobileStore(api: api, journalDirectory: f.directory)
    reopened.bots = [chatBot]
    let lost = try #require(reopened.outstandingReceipts["a"]?.first)
    let check = Task { await reopened.refreshReceipt(lost, for: "a", in: reopened.connectionID) }
    let lookup = try await f.next("/api/bots/a/messages/by-client/" + lost.id)
    #expect(lookup.request.httpMethod == "GET")
    lookup.finish(#"{"queued":true,"task_id":41}"#, status: 202)
    let status = try await f.next("/api/bots/a/messages/41")
    #expect(status.request.httpMethod == "GET")
    let failed = outcome != "sent"
    let state = failed ? "not_sent" : "sent"
    status.finish(#"{"id":41,"kind":"task","state":"\#(state)","detail":"\#(outcome)","text":"offline","at_ms":10}"#)
    #expect(await check.value == false)
    #expect((reopened.listSnapshot.rowsByBot["a"]?.failedSend ?? false) == failed)
    let restored = MobileStore(api: api, journalDirectory: f.directory)
    for store in [reopened, restored] {
        #expect(store.outstandingReceipts.isEmpty)
        #expect(store.chats["a"]?.draft.isEmpty != false)
        if failed {
            #expect(store.chats["a"]?.outbox.first?.delivery == .failed(outcome))
        } else {
            #expect(store.chats["a"]?.outbox.isEmpty != false)
        }
        await ChatRequests.expectNoRequests(to: [f.host]) {
            await store.trackReceipts(in: store.connectionID)
            #expect(await store.refreshReceipt(lost, for: "a", in: store.connectionID) == false)
        }
    }
}

@MainActor @Test func defaultMidTurnSendSteersWorkingBotInsteadOfEnqueuing() async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"terminal_turn_steer":true,"codex_turn_steer":true,"attachments":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"},"active_human_task":41}],"templates":[]}"#.utf8))
    #expect(workspace.currentTurnSteer == true)
    #expect(workspace.terminalTurnSteer == true)
    #expect(workspace.codexTurnSteer == true)
    #expect(workspace.agents.first?.activeHumanTask == 41)
    f.store.activate(api, workspace: workspace)
    f.store.bots = [chatBot]
    f.store.setDraft("actually pivot to plan B", for: chatBot, in: f.connection)

    let write = try #require(f.store.submit("actually pivot to plan B", to: chatBot, in: f.connection))
    let steer = try await f.next("/api/agents/t1/123/steer")
    #expect(steer.request.httpMethod == "POST")
    let body = try #require(steer.jsonBody())
    let outboxID = try #require(f.store.chats["a"]?.outbox.first?.id)
    #expect(body["text"] as? String == "actually pivot to plan B")
    #expect(body["expected_core"] as? String == "core-1")
    #expect(body["reference"] as? String == "current")
    #expect(body["client_message_id"] as? String == outboxID)
    #expect(body["expected_human_task"] as? Int == 41)
    steer.finish(#"{"delivered":true,"task_id":77}"#)
    await write.value

    let item = try #require(f.store.chats["a"]?.outbox.first)
    #expect(item.delivery == .accepted)
    #expect(item.taskID == 77)
    #expect(item.session == SessionRef(core: "core-1", address: "t1", createdMs: 123))
    #expect(f.store.chats["a"]?.draft == "")
}

@MainActor @Test(arguments: [409, 404])
func defaultMidTurnSteerFallsBackToEnqueueOnceOnTurnEnded(status: Int) async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: workspace)
    f.store.bots = [chatBot]

    let write = try #require(f.store.submit("catch this", to: chatBot, in: f.connection))
    let steer = try await f.next("/api/agents/t1/123/steer")
    let steerBody = try #require(steer.jsonBody())
    let clientID = try #require(steerBody["client_message_id"] as? String)
    #expect(steerBody["expected_human_task"] == nil)
    steer.finish(#"{"error":"The intended turn is no longer available."}"#, status: status)

    let fallback = try await f.next("/api/bots/a/messages")
    #expect(fallback.request.httpMethod == "POST")
    let fallbackBody = try #require(fallback.jsonBody())
    #expect(fallbackBody["client_message_id"] as? String == clientID)
    #expect(fallbackBody["text"] as? String == "catch this")
    fallback.finish(#"{"queued":true,"task_id":88}"#, status: 202)
    await write.value

    let item = try #require(f.store.chats["a"]?.outbox.first)
    #expect(item.id == clientID)
    #expect(item.delivery == .queued)
    #expect(item.taskID == 88)
    #expect(item.session == SessionRef(core: "", address: "a", createdMs: 0))
}

@MainActor @Test(arguments: [(408, false), (429, false), (500, true), (503, true), (504, true), (503, false)])
func busyServerSteerFallsBackToTheQueueUnlessItCouldArriveTwice(status: Int, knowsBothAsOne: Bool) async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"steer_queue_fallback":\#(knowsBothAsOne),"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: workspace)
    f.store.bots = [chatBot]

    let write = try #require(f.store.submit("do not lose this", to: chatBot, in: f.connection))
    let steer = try await f.next("/api/agents/t1/123/steer")
    let steerBody = try #require(steer.jsonBody())
    let clientID = try #require(steerBody["client_message_id"] as? String)
    steer.finish(#"{"error":"Busy"}"#, status: status)

    if status >= 500 && !knowsBothAsOne {
        // An older server may have typed it and would type the queued copy too.
        await write.value
        let item = try #require(f.store.chats["a"]?.outbox.first)
        guard case .uncertain = item.delivery else { Issue.record("Expected uncertain, got \(item.delivery)"); return }
        return
    }
    let fallback = try await f.next("/api/bots/a/messages")
    let body = try #require(fallback.jsonBody())
    #expect(body["client_message_id"] as? String == clientID)
    #expect(body["text"] as? String == "do not lose this")
    fallback.finish(#"{"queued":true,"task_id":88}"#, status: 202)
    await write.value

    let item = try #require(f.store.chats["a"]?.outbox.first)
    #expect(item.id == clientID)
    #expect(item.delivery == .queued)
    #expect(item.taskID == 88)
}

@MainActor @Test func idleBotOrServerWithoutSteerCapabilityEnqueuesDirectly() async throws {
    for (label, json) in [
        ("idle", #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"idle"}}],"templates":[]}"#),
        ("no_steer_cap", #"{"core":"core-1","bot_message_queue":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#)
    ] {
        let f = ChatFixture()
        let api = try #require(f.store.api)
        let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(json.utf8))
        f.store.activate(api, workspace: workspace)
        f.store.bots = [chatBot]

        let write = try #require(f.store.submit("hello \(label)", to: chatBot, in: f.connection))
        let enqueue = try await f.next("/api/bots/a/messages")
        let body = try #require(enqueue.jsonBody())
        #expect(body["text"] as? String == "hello \(label)")
        enqueue.finish(#"{"queued":true,"task_id":51}"#, status: 202)
        await write.value
        #expect(f.store.chats["a"]?.outbox.first?.delivery == .queued)
    }
}

@MainActor @Test func steeredMessageReconcilesWithHistoryAndSSEWithoutDuplicates() async throws {
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let session = SessionRef(core: "core-1", address: "t1", createdMs: 123)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: workspace)
    f.store.bots = [chatBot]

    let write = try #require(f.store.submit("mid-turn steer", to: chatBot, in: f.connection))
    let steer = try await f.next("/api/agents/t1/123/steer")
    steer.finish(#"{"delivered":true,"task_id":77}"#)
    await write.value

    var chat = try #require(f.store.chats["a"])
    chat.select(session)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 70, kind: "task", state: "sent", text: "original task", atMs: 1_000)
    ], before: nil))

    // Before history echoes, there is exactly one optimistic bubble for "mid-turn steer".
    let preEchoLines = chat.lines.filter { $0.role == .person && $0.text == "mid-turn steer" }
    #expect(preEchoLines.count == 1)
    #expect(preEchoLines.first?.delivery == .accepted)
    let localID = try #require(preEchoLines.first?.id)

    // 1. SSE echoes pending steer task: still exactly one bubble.
    chat.upsertHistoryItem(HistoryPage.Item(id: 77, kind: "task", state: "pending", text: "mid-turn steer", atMs: 2_000, detail: "steer"))
    let pendingLines = chat.lines.filter { $0.role == .person && $0.text == "mid-turn steer" }
    #expect(pendingLines.count == 1)

    // 2. SSE / history echoes sent steer task: zero duplicates, outbox cleared, status cleared cleanly.
    chat.upsertHistoryItem(HistoryPage.Item(id: 77, kind: "task", state: "sent", text: "mid-turn steer", atMs: 2_000, detail: "steer"))
    let finalLines = chat.lines.filter { $0.role == .person && $0.text == "mid-turn steer" }
    #expect(finalLines.count == 1)
    #expect(finalLines.first?.localID == localID)
    #expect(finalLines.first?.delivery == nil)
    #expect(finalLines.first?.pending == false)
    #expect(chat.outbox.isEmpty)
}

@MainActor @Test func steerReceiptDecodesQueuedPayloadWithoutDeliveredKey() async throws {
    let queuedReceipt = try WorkspaceAPI.decoder.decode(SteerReceipt.self, from: Data(#"{"queued":true,"task_id":123}"#.utf8))
    #expect(queuedReceipt.delivered == nil)
    #expect(queuedReceipt.queued == true)
    #expect(queuedReceipt.taskId == 123)
    #expect(queuedReceipt.delivery == .queued)

    let missingIDReceipt = try WorkspaceAPI.decoder.decode(SteerReceipt.self, from: Data(#"{"queued":true}"#.utf8))
    #expect(missingIDReceipt.delivered == nil)
    #expect(missingIDReceipt.delivery == .uncertain("The server queued this message without a tracking ID."))

    let f = ChatFixture()
    let api = try #require(f.store.api)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: workspace)
    f.store.bots = [chatBot]

    let write = try #require(f.store.submit("queued steer", to: chatBot, in: f.connection))
    let steer = try await f.next("/api/agents/t1/123/steer")
    steer.finish(#"{"queued":true,"task_id":123}"#, status: 202)
    await write.value

    let item = try #require(f.store.chats["a"]?.outbox.first)
    #expect(item.delivery == .queued)
    #expect(item.taskID == 123)
}

@MainActor @Test func midTurnSendWithAttachmentsRequiresExplicitAttachmentsCapabilityToSteer() async throws {
    let photo = TaskAttachment(name: "snap.jpg", mime: "image/jpeg", data: Data([1, 2, 3]))

    // 1. When workspace omits "attachments" (roster.attachments == nil), sends with attachments must fall back to enqueue.
    do {
        let f = ChatFixture()
        let api = try #require(f.store.api)
        let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
            #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#.utf8))
        #expect(workspace.attachments == nil)
        f.store.activate(api, workspace: workspace)
        f.store.bots = [chatBot]

        let write = try #require(f.store.submit("with photo", attachments: [photo], to: chatBot, in: f.connection))
        let enqueue = try await f.next("/api/bots/a/messages/with-files")
        #expect(enqueue.request.httpMethod == "POST")
        enqueue.finish(#"{"queued":true,"task_id":91}"#, status: 202)
        await write.value

        let item = try #require(f.store.chats["a"]?.outbox.first)
        #expect(item.delivery == .queued)
        #expect(item.taskID == 91)
    }

    // 2. When workspace explicitly advertises attachments: true, mid-turn sends with attachments steer directly.
    do {
        let f = ChatFixture()
        let api = try #require(f.store.api)
        let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
            #"{"core":"core-1","bot_message_queue":true,"current_turn_steer":true,"attachments":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"working"}}],"templates":[]}"#.utf8))
        #expect(workspace.attachments == true)
        f.store.activate(api, workspace: workspace)
        f.store.bots = [chatBot]

        let write = try #require(f.store.submit("steer photo", attachments: [photo], to: chatBot, in: f.connection))
        let steer = try await f.next("/api/agents/t1/123/steer/with-files")
        #expect(steer.request.httpMethod == "POST")
        steer.finish(#"{"delivered":true,"task_id":92}"#)
        await write.value

        let item = try #require(f.store.chats["a"]?.outbox.first)
        #expect(item.delivery == .accepted)
        #expect(item.taskID == 92)
    }
}

@MainActor @Test func immediateSendClearsDraftBeforeNetworkAndRestoresOnlyOnFailureIfUnchanged() async throws {
    let photo = TaskAttachment(name: "clip.jpg", mime: "image/jpeg", data: Data([9, 8, 7]))
    let f = ChatFixture()
    let api = try #require(f.store.api)
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(
        #"{"core":"core-1","bot_message_queue":true,"agents":[{"address":"t1","name":"alpha","state":"live","created_ms":123,"status":{"state":"idle"}}],"templates":[]}"#.utf8))
    f.store.activate(api, workspace: workspace)
    f.store.bots = [chatBot]

    // 1. Successful send clears draft & attachments synchronously before POST finishes.
    f.store.setDraft("ship it", attachments: [photo], for: chatBot, in: f.connection)
    let write = try #require(f.store.submit("ship it", attachments: [photo], to: chatBot, in: f.connection))
    #expect(f.store.chats["a"]?.draft == "")
    #expect(f.store.chats["a"]?.draftAttachments.isEmpty == true)
    #expect(f.store.chats["a"]?.lines.last?.text == "ship it")
    #expect(f.store.chats["a"]?.lines.last?.pending == true)
    let enqueue = try await f.next("/api/bots/a/messages/with-files")
    enqueue.finish(#"{"queued":true,"task_id":101}"#, status: 202)
    await write.value
    #expect(f.store.chats["a"]?.draft == "")
    #expect(f.store.chats["a"]?.draftAttachments.isEmpty == true)

    // 2. Failed send restores cleared draft & attachments when user has not typed a new draft.
    f.store.setDraft("retry me", attachments: [photo], for: chatBot, in: f.connection)
    let failing = try #require(f.store.submit("retry me", attachments: [photo], to: chatBot, in: f.connection))
    #expect(f.store.chats["a"]?.draft == "")
    #expect(f.store.chats["a"]?.draftAttachments.isEmpty == true)
    let failReq = try await f.next("/api/bots/a/messages/with-files")
    failReq.finish(#"{"error":"Agent unavailable","outcome":"not_sent"}"#, status: 409)
    await failing.value
    #expect(f.store.chats["a"]?.draft == "retry me")
    #expect(f.store.chats["a"]?.draftAttachments == [photo])

    // 3. Failed send does NOT overwrite a newer draft composed while the send was in flight.
    f.store.setDraft("first try", attachments: [], for: chatBot, in: f.connection)
    let failing2 = try #require(f.store.submit("first try", to: chatBot, in: f.connection))
    #expect(f.store.chats["a"]?.draft == "")
    f.store.setDraft("newer message", for: chatBot, in: f.connection)
    let failReq2 = try await f.next("/api/bots/a/messages")
    failReq2.finish(#"{"error":"Agent unavailable","outcome":"not_sent"}"#, status: 409)
    await failing2.value
    #expect(f.store.chats["a"]?.draft == "newer message")
}

@Test func transcriptUnwrapsLaunchJSONAndHandoffEnvelopesWithoutGiantBlueBubble() {
    // 1. JSON launch envelope (`profiles.rs::launch_message`)
    let launchJSON = Transcript.launchMessagePrefix + #"{"standing_instructions":"You are a helpful bot with long standing instructions.","current_task":"[SwarmHub message #42]\nQuick question"}"#
    let launchLines = Transcript.tasks(launchJSON, id: "h1", at: 1000, state: "sent")
    #expect(launchLines.count == 1)
    #expect(launchLines.first?.role == .person)
    #expect(launchLines.first?.text == "Quick question")

    // 2. Chat handoff preamble followed by `Current user message:`
    let handoff = """
    Standing instructions for this whole conversation:
    Long persona instructions.

    My first message:
    [SwarmHub chat handoff abc123 r1-2] You are continuing a conversation this bot already had.

    ## task
    Earlier turn

    Current user message:
    What is the status?

    [SwarmHub current state]
    - Other bots here now: "Beta".

    Standing mission: Ship v2.
    """
    let handoffLines = Transcript.tasks(handoff, id: "h2", at: 2000, state: "sent")
    #expect(handoffLines.count == 1)
    #expect(handoffLines.first?.role == .person)
    #expect(handoffLines.first?.text == "What is the status?")

    // 3. Standalone conversation handoff without a user message must render as system, never a blue bubble.
    let standaloneHandoff = "[SwarmHub chat handoff abc123 r1-2] You are continuing a conversation this bot already had.\n\n## task\nEarlier turn"
    let handoffOnlyLines = Transcript.tasks(standaloneHandoff, id: "h3", at: 3000, state: "sent")
    #expect(handoffOnlyLines.count == 1)
    #expect(handoffOnlyLines.first?.role == .system)
    #expect(handoffOnlyLines.first?.text == "Conversation handoff")
}

@MainActor @Test func reconcileSessionLoadsSingleBotCacheSynchronouslyBeforeFullCacheLoad() throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("swarmhub-fast-cache-\(UUID().uuidString)", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: dir) }
    let api = WorkspaceAPI(base: URL(string: "https://example.invalid")!, token: "tok")
    let cacheFile = ChatHistoryCache.file(for: api, directory: dir)
    let session = SessionRef(core: "c1", address: "t1", createdMs: 55)
    let bot = Bot(id: "fast-bot", name: "Fast", agentName: "fast", main: false, template: "", model: "", instructions: "", latestSession: session)

    // Seed cache on disk via a separate writer instance and flush synchronously.
    let seedCache = ChatHistoryCache(file: cacheFile)
    seedCache.save(ChatHistoryCache.SavedBot(
        session: session,
        botName: "Fast",
        items: [HistoryPage.Item(id: 7, kind: "reply", state: "saved", text: "Instant reply", atMs: 7000)],
        before: nil,
        notices: [],
        readTarget: nil
    ), for: bot.id)
    seedCache.flush()

    // Reopen MobileStore and immediately open the bot without awaiting `waitForHistoryCacheLoad()`.
    let store = MobileStore(api: api, journalDirectory: dir)
    store.bots = [bot]
    let resolved = store.reconcileSessionIfNeeded(for: bot, in: store.connectionID)
    #expect(resolved == session)
    #expect(store.chats[bot.id]?.loaded == true)
    #expect(store.chats[bot.id]?.lines.map(\.text) == ["Instant reply"])
}

@Test func plainUserMessageStartingWithSwarmHubHandoffIsPreserved() {
    let plain = "SwarmHub handoff missed my last note"
    let lines = Transcript.tasks(plain, id: "p1", at: 1000, state: "sent")
    #expect(lines.count == 1)
    #expect(lines.first?.role == .person)
    #expect(lines.first?.text == plain)
}

@Test func chainedHandoffAndCarryOverWithQuotedMarkersSplitCleanly() {
    // 1. Chained handoff with embedded `My first message:` and earlier `Current user message:`
    let chained = """
    [SwarmHub chat handoff abc123 r1-3] You are continuing a conversation this bot already had.

    My first message:
    Embedded turn 1

    ## reply
    Earlier answer

    Current user message:
    Earlier handoff question

    ## reply
    Second answer

    Current user message:
    Final user question
    """
    let chainedLines = Transcript.tasks(chained, id: "c1", at: 2000, state: "sent")
    #expect(chainedLines.count == 1)
    #expect(chainedLines.first?.role == .person)
    #expect(chainedLines.first?.text == "Final user question")

    // 2. CRLF variant of chained handoff
    let crlf = "[SwarmHub handoff xyz] Context\r\n\r\nCurrent user message:\r\nOlder\r\n\r\nCurrent user message:\r\nLatest CRLF message"
    let crlfLines = Transcript.tasks(crlf, id: "c2", at: 2500, state: "sent")
    #expect(crlfLines.count == 1)
    #expect(crlfLines.first?.role == .person)
    #expect(crlfLines.first?.text == "Latest CRLF message")

    // 3. Carry-over summary containing quoted markers before `\n\n---\n\n`
    let carryOver = """
    \(Transcript.carryOverLead)
    Summary of earlier chat:

    My first message:
    Quoted turn 1

    Current user message:
    Quoted follow-up

    ---

    Actual new question
    """
    let carryLines = Transcript.tasks(carryOver, id: "c3", at: 3000, state: "sent")
    #expect(carryLines.count == 1)
    #expect(carryLines.first?.role == .person)
    #expect(carryLines.first?.text == "Actual new question")
}

@Test func trailingNewlineAfterResultsHintFooterIsStripped() {
    let message = "Finished the report.\n\n" + Transcript.resultsHintFooter + "\n\n"
    let lines = Transcript.tasks(message, id: "r1", at: 4000, state: "sent")
    #expect(lines.count == 1)
    #expect(lines.first?.role == .person)
    #expect(lines.first?.text == "Finished the report.")
}

@MainActor @Test func applyAfterDeltaUpdatesLatestPageForSubsequentPollNoOp() {
    var chat = MobileStore.Chat()
    chat.botName = "Jarvis"
    chat.select(SessionRef(core: "c1", address: "t1", createdMs: 1))

    let item1 = HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Hello", atMs: 100)
    let item2 = HistoryPage.Item(id: 11, kind: "reply", state: "sent", text: "Hi there", atMs: 200)
    let page1 = HistoryPage(items: [item1, item2], before: nil)
    chat.apply(page1, before: nil)
    #expect(chat.latestPage == page1)

    let item3 = HistoryPage.Item(id: 12, kind: "reply", state: "sent", text: "Delta update", atMs: 300)
    chat.applyDelta(HistoryPage(items: [item3], before: nil), after: 11)
    #expect(chat.lines.map(\.text) == ["Hello", "Hi there", "Delta update"])

    // Unchanged full poll matching what applyDelta already merged must still advance latestPage.
    let page2 = HistoryPage(items: [item1, item2, item3], before: nil)
    chat.apply(page2, before: nil)
    #expect(chat.latestPage == page2)
    #expect(chat.lines.map(\.text) == ["Hello", "Hi there", "Delta update"])

    // Subsequent identical poll hits the `guard page != latestPage else { return }` fast path.
    chat.apply(page2, before: nil)
    #expect(chat.latestPage == page2)
    #expect(chat.lines.map(\.text) == ["Hello", "Hi there", "Delta update"])
}

// MARK: Saved messages and current ones

private let newestPage = #"{"items":[{"id":11,"kind":"reply","state":"sent","text":"newest","at_ms":11}],"before":null,"more":false}"#

private func botDirectory(_ extra: String = "") -> String {
    #"{"bots":[{"id":"a","name":"Alpha","agent_name":"alpha","main":false,"template":"codex","model":"","instructions":"","# +
        #""projects":[],"unread":0,"read_through":0"# + extra + "}]}"
}

@MainActor private func waitFor(_ condition: () -> Bool) async throws {
    for _ in 0..<500 {
        if condition() { return }
        try await Task.sleep(for: .milliseconds(10))
    }
    Issue.record("The expected state did not come")
}

extension ChatFixture {
    /// The app after a restart: the chat read before is on this phone.
    fileprivate func reopened() async throws -> MobileStore {
        await store.waitForHistoryCacheWrites()
        let next = MobileStore(api: try #require(store.api), journalDirectory: directory)
        next.chatPatience = .seconds(60)
        await next.waitForHistoryCacheLoad()
        return next
    }
    fileprivate func answerDirectory(of store: MobileStore, _ extra: String = "") async throws {
        let refresh = Task { await store.refresh(in: store.connectionID, lightweight: true) }
        try await next("/api/bots").finish(botDirectory(extra))
        try await next("/api/workspace").finish(workspace)
        await refresh.value
    }
}

@Test func anOpeningChatWaitsThenShowsSavedMessagesAsSaved() {
    var opening = ChatOpening()
    #expect(opening.content(confirmed: false, hasSavedMessages: true) == .loading)
    #expect(opening.content(confirmed: true, hasSavedMessages: true) == .current)
    opening.failed()
    #expect(opening.content(confirmed: false, hasSavedMessages: true) == .loading, "one failure is not an outage")
    opening.failed()
    #expect(opening.content(confirmed: false, hasSavedMessages: true) == .saved)
    #expect(opening.content(confirmed: false, hasSavedMessages: false) == .loading, "there is nothing saved to show")
    #expect(opening.content(confirmed: true, hasSavedMessages: true) == .current)

    var back = ChatOpening(reading: true)
    #expect(back.content(confirmed: false, hasSavedMessages: true) == .current, "a chat being read is not blanked")
    back.waitedTooLong()
    #expect(back.content(confirmed: false, hasSavedMessages: true) == .saved)
}

@MainActor @Test func aSavedChatLoadsFirstAndOpensAtOnceWhenItIsUpToDate() async throws {
    let f = ChatFixture()
    try await f.open()
    let store = try await f.reopened()
    store.chatDidAppear("a")
    #expect(store.chats["a"]?.lines.map(\.text) == ["repeat"])
    #expect(store.chatContent(for: "a") == .loading)

    let load = Task { await store.loadChat(chatBot, in: store.connectionID) }
    try await f.next("/api/history/c/t1/1").finish(newestPage)
    await load.value
    #expect(store.chatContent(for: "a") == .loading, "the bot may be in another session by now")
    try await f.answerDirectory(of: store)
    #expect(store.chatContent(for: "a") == .current)
    #expect(store.chats["a"]?.lines.map(\.text) == ["repeat", "newest"])

    store.chatDidDisappear("a")
    #expect(store.chatContent(for: "a") == .current, "no loading state in the first frame")
    store.chatDidAppear("a")
    #expect(store.chatContent(for: "a") == .current)

    // The list learns of a newer line while the chat is closed.
    store.chatDidDisappear("a")
    try await f.answerDirectory(of: store, #","last":{"kind":"reply","state":"sent","text":"later","at_ms":999}"#)
    #expect(store.chatContent(for: "a") == .loading)
    store.chatDidAppear("a")
    #expect(store.chatContent(for: "a") == .loading)
}

@MainActor @Test func aChatBeingReadStaysWhenTheAppComesBackAndIsMarkedWhenTheServerIsSlow() async throws {
    let f = ChatFixture()
    let store = f.store
    store.chatPatience = .milliseconds(30)
    try await f.open()
    try await f.answerDirectory(of: store)
    store.chatDidAppear("a")
    #expect(store.chatContent(for: "a") == .current)

    store.cameToFront()
    #expect(store.chatContent(for: "a") == .current && store.chats["a"]?.lines.isEmpty == false)
    try await waitFor { store.chatContent(for: "a") == .saved }
    store.cameToFront()
    #expect(store.chatContent(for: "a") == .saved, "the mark stays until the server answers")

    let load = Task { await store.loadChat(chatBot, in: f.connection) }
    try await f.next("/api/history/c/t1/1").finish(newestPage)
    await load.value
    try await f.answerDirectory(of: store)
    #expect(store.chatContent(for: "a") == .current)
    #expect(store.chats["a"]?.lines.map(\.text) == ["repeat", "newest"])

    store.chatDidDisappear("a")
    store.cameToFront()
    #expect(store.chatContent(for: "a") == .loading, "a chat that was closed is confirmed again first")
}

@MainActor @Test func withoutAConnectionTheSavedMessagesAreMarkedAndNothingUnsentIsLost() async throws {
    let f = ChatFixture()
    try await f.open()
    let store = try await f.reopened()
    store.chatDidAppear("a")
    let send = try #require(store.submit("waiting", to: chatBot, in: store.connectionID))
    defer { send.cancel() }
    store.setDraft("still typing", for: chatBot, in: store.connectionID)

    #expect(store.chatContent(for: "a") == .loading)
    let waiting = try #require(store.chats["a"]).outgoingOnly()
    #expect(waiting.lines.map(\.text) == ["waiting"], "what was sent stays in view, the old messages do not")
    #expect(!waiting.hasServerMessages && waiting.draft == "still typing")

    for expected in [ChatContent.loading, .saved] {
        let load = Task { await store.loadChat(chatBot, in: store.connectionID) }
        try await f.next("/api/history/c/t1/1").loseResponse()
        await load.value
        #expect(store.chatContent(for: "a") == expected)
    }
    #expect(store.chats["a"]?.problem != nil)
    #expect(store.chats["a"]?.lines.map(\.text) == ["repeat", "waiting"])

    let load = Task { await store.loadChat(chatBot, in: store.connectionID) }
    try await f.next("/api/history/c/t1/1").finish(newestPage)
    await load.value
    let refresh = Task { await store.refresh(in: store.connectionID, lightweight: true) }
    defer { refresh.cancel() }
    try await f.next("/api/bots").finish(botDirectory())
    try await waitFor { store.chatContent(for: "a") == .current }
    #expect(store.chats["a"]?.lines.contains { $0.text == "waiting" } == true)
    #expect(store.chats["a"]?.draft == "still typing")
}

@MainActor @Test func aReturnToTheFrontFindsTheNewSessionBeforeTheSlowReadsOfTheList() async throws {
    let f = ChatFixture()
    let store = f.store
    store.chatPatience = .seconds(60)
    try await f.open()
    try await f.answerDirectory(of: store)
    store.chatDidAppear("a")
    store.cameToFront()

    // Only the directory answers. Approvals, helpers and the agent list are still held.
    let refresh = Task { await store.refresh(in: f.connection) }
    defer { refresh.cancel() }
    try await f.next("/api/bots").finish(botDirectory(#","latest_session":{"core":"c","address":"t2","created_ms":2}"#))
    let page = try await f.next("/api/history/c/t2/2")
    #expect(store.chats["a"]?.session == SessionRef(core: "c", address: "t2", createdMs: 2))
    #expect(store.chatContent(for: "a") != .saved && store.chats["a"]?.lines.isEmpty == true)
    page.finish(newestPage)
    try await waitFor { store.isCurrent("a") }
    #expect(store.chats["a"]?.lines.map(\.text) == ["newest"])
    store.cameToFront()
}

// MARK: The bot on the message box, and the server's status beside the model

@Test func theBotOnTheMessageBoxSaysOneSentence() {
    let since = Date(timeIntervalSince1970: 1_796_306_400)
    func line(_ place: ListPlace, sleeping: Bool = false, plan: TurnPlan? = nil, helpersOnly: Bool = false) -> ChatStandLine {
        .make(name: "Apex", place: place, sleeping: sleeping, plan: plan, helpersOnly: helpersOnly, since: since, locale: "en")
    }
    #expect(line(.needsYou) == ChatStandLine(text: "Apex waits for you", speaks: true, since: nil))
    #expect(line(.working) == ChatStandLine(text: "Working", speaks: true, since: since))
    #expect(line(.working, helpersOnly: true) == ChatStandLine(text: "Its helpers are working", speaks: true, since: nil))
    #expect(line(.resting) == ChatStandLine(text: "Apex is ready", speaks: false, since: nil))
    #expect(line(.sleeping, sleeping: true).text == "Apex is asleep and wakes when you write")
    let plan = TurnPlan(intro: "Moving the models", steps: [TodoStep(title: "Move", status: .inProgress)])
    #expect(line(.working, plan: plan).text == "Moving the models")
    #expect(line(.needsYou, plan: plan).text == "Apex waits for you", "a need comes before the plan")
    #expect(ChatStandLine.make(name: "Apex", place: .resting, sleeping: false, waking: true, locale: "en")
        == ChatStandLine(text: "Waking up…", speaks: true, since: nil, waking: true))
    #expect(ChatStandLine.make(name: "Apex", place: .resting, sleeping: false, waking: true, locale: "pl").text == "Budzi się…")
    #expect(ChatStandLine.make(name: "Apex", place: .working, sleeping: false, waking: true, locale: "en").text == "Working")

    let now = Date(timeIntervalSince1970: 1_800_000_000)
    let nowMs = Int64(now.timeIntervalSince1970 * 1000)
    let pendingStatus = Workspace.TaskStatus(bot: "a", clientId: "c1", taskId: 10, revision: "r1", state: "received", text: "Message received.", final: false, delivery: "pending", cancellable: true, waking: false, deliveredMs: nil)
    let wakingStatus = Workspace.TaskStatus(bot: "a", clientId: "c1", taskId: 10, revision: "r1", state: "received", text: "Message received.", final: false, delivery: "sent", cancellable: false, waking: true, deliveredMs: nowMs)
    let queuedLine = ChatLine(id: "u1", role: .person, text: "hi", atMs: nowMs, pending: false, delivery: .queued, journalID: 10)
    let deliveredLine = ChatLine(id: "u2", role: .person, text: "hi", atMs: nowMs, pending: false, delivery: .accepted, journalID: 10)
    let replyLine = ChatLine(id: "b1", role: .bot, text: "ok", atMs: nowMs + 1000, journalID: 11)
    let failedLine = ChatLine(id: "u3", role: .person, text: "hi", atMs: nowMs, pending: false, delivery: .failed("err"), journalID: 10)

    #expect(!ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: [pendingStatus], lines: [queuedLine], now: now.addingTimeInterval(2)))
    #expect(ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: [wakingStatus], lines: [deliveredLine], now: now.addingTimeInterval(5)))
    #expect(!ChatStandLine.isWakingUp(botID: "other", place: .resting, stopping: false, taskStatuses: [wakingStatus], lines: [], now: now.addingTimeInterval(5)))
    #expect(!ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: [wakingStatus], lines: [deliveredLine], now: now.addingTimeInterval(ChatStandLine.wakingTimeout + 1)))
    #expect(!ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: true, taskStatuses: [wakingStatus], lines: [deliveredLine], now: now.addingTimeInterval(2)))
    #expect(!ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: nil, lines: [deliveredLine, replyLine], now: now.addingTimeInterval(2)))
    #expect(!ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: nil, lines: [failedLine], now: now.addingTimeInterval(2)))
    #expect(ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: nil, lines: [deliveredLine], now: now.addingTimeInterval(5)))
    #expect(!ChatStandLine.isWakingUp(botID: "a", place: .resting, stopping: false, taskStatuses: nil, lines: [deliveredLine], now: now.addingTimeInterval(ChatStandLine.wakingTimeout + 1)))
}

@Test func theServersReadingsAreTakenOutOfTheWorkspace() throws {
    let json = #"""
    {"core":"c","agents":[{"address":"t1","name":"apex-a","state":"live","created_ms":1,"status":{"state":"working"}},
                          {"address":"t2","name":"bolt-b","state":"live","created_ms":2,"status":{"state":"working"},"background_only":true}],
     "templates":[{"name":"claude","runtime":{"harness":"Claude Code","display_name":"Claude"}}],
     "ai_quota":[{"provider":"Claude","primary":{"used_percent":12,"window_mins":300},"secondary":{"used_percent":41,"window_mins":10080},"updated_ms":5}],
     "server_load":{"one_minute_load_average":0.42,"cpu_cores":8}}
    """#
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(json.utf8))
    let status = ServerStatus(workspace, server: "mini")
    #expect(status.loadText == "0.42")
    let apex = Bot(id: "a", name: "Apex", agentName: "apex-a", main: false, template: "claude", model: "opus", instructions: "")
    let bolt = Bot(id: "b", name: "Bolt", agentName: "bolt-b", main: false, template: "claude", model: "opus", instructions: "")
    #expect(status.quota(for: apex, workspace: workspace)?.quota.leadingWindow?.usedPercent == 41)
    #expect(workspace.withoutReadings.aiQuota == nil && workspace.withoutReadings.serverLoad == nil && workspace.withoutReadings.agents == workspace.agents)
    // An older server sends neither.
    let older = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[]}"#.utf8))
    #expect(ServerStatus(older, server: "mini") == ServerStatus())

    let helpers = try WorkspaceAPI.decoder.decode(HelperList.self, from: Data(#"""
    {"core":"c","parent":{"address":"t1","created_ms":1},
     "helpers":[{"address":"t3","created_ms":3,"name":"One","state":"live","status":{"state":"working"}},
                {"address":"t4","created_ms":4,"name":"Two","state":"live","status":{"state":"idle"},"answered":true}],
     "codex_threads":[{"id":"x","parent":"root","name":"Review","created_ms":5,"state":"working"}]}
    """#.utf8))
    let counts = BotListModel.workingAgents([apex, bolt], workspace: workspace, helperLists: ["a": helpers])
    #expect(counts == WorkingAgentCounts(bots: 1, helpers: 2), "a command left running is no turn, an answered helper no work")
    #expect(counts?.wideText(locale: "en") == "3 (1b · 2h)" && counts?.narrowText == "3")
    #expect(BotListModel.workingAgents([apex], workspace: nil, helperLists: [:]) == nil, "not read yet is not nobody")
}

@Test func limitWindowsAreNamedByTheirLength() {
    func name(_ mins: Int?) -> String { ServerStatus.windowName(.init(usedPercent: 1, windowMins: mins), locale: "en") }
    #expect([name(10_080), name(20_160), name(1_440), name(300), name(45), name(nil)] == ["Weekly", "2-week", "1-day", "5-hour", "45-minute", "Limit"])
}

struct StructuredSessionTests {
    private func agent(_ extra: String) throws -> Agent {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Agent.self, from: Data(#"{"address":"t1","name":"x","state":"live","created_ms":5\#(extra)}"#.utf8))
    }

    @Test func anAgentSaysWhetherItHasATerminal() throws {
        let stream = try agent(#","turn_transport":"claude_stream","interactive":false"#)
        #expect(stream.turnTransport == "claude_stream" && !stream.hasTerminal)
        let older = try agent("")
        #expect(older.turnTransport == nil && older.interactive == nil && older.hasTerminal)
    }

    @Test func aClaudeErrorRowIsNoOrdinaryReply() {
        let text = "Claude Code ended this turn with an error (overloaded_error): Overloaded"
        let failed = Transcript.lines(from: HistoryPage.Item(id: 2, kind: "reply", state: "received", text: text, atMs: 1,
                                                             detail: "Claude Code error", replyToId: 1))
        #expect(failed.count == 1 && failed[0].isClaudeError && failed[0].text == text && failed[0].replyToID == 1 && failed[0].choices == nil)
        let answered = Transcript.lines(from: HistoryPage.Item(id: 3, kind: "reply", state: "received", text: "Done.", atMs: 2))
        #expect(answered.first?.isClaudeError == false)
    }
}
