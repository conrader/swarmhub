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
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() { Self.lock.withLock { Self.pending.append(self) } }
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
}

@MainActor private struct ChatFixture {
    let host = UUID().uuidString.lowercased() + ".test"
    let store: MobileStore
    let workspace = #"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1}],"templates":[]}"#
    let emptyFeed = #"{"items":[],"more":false}"#
    let oldPage = #"{"items":[{"id":10,"kind":"task","state":"sent","text":"repeat","at_ms":10}],"before":10}"#
    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [ChatRequests.self]
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: "fixture")
        api.session = URLSession(configuration: config)
        store = MobileStore(api: api)
    }
    func next(_ path: String) async throws -> ChatRequests { try await ChatRequests.next(path, host: host) }
    func open() async throws {
        let open = Task { await store.loadChat(chatBot) }
        try await next("/api/workspace").finish(workspace)
        try await next("/api/history/c/t1/1").finish(oldPage)
        let feed = try await next("/api/bots/history")
        #expect(store.chats["a"]?.lines.last?.id == "h10", "first paint is independent of the held notice feed")
        feed.finish(emptyFeed)
        await open.value
    }
}

@MainActor @Test func twoSendsSurviveHeldPaginationAndARefreshAndKeepANewerDraft() async throws {
    let f = ChatFixture()
    try await f.open()
    let older = Task { await f.store.loadOlder(chatBot) }
    let old = try await f.next("/api/history/c/t1/1")
    #expect(old.request.url?.query == "before=10")
    let refresh = Task { await f.store.loadChat(chatBot) }
    try await f.next("/api/workspace").finish(f.workspace)
    let held = try await f.next("/api/history/c/t1/1")

    f.store.setDraft("repeat", for: chatBot)
    let first = try #require(f.store.submit("repeat", to: chatBot))
    try await f.next("/api/workspace").finish(f.workspace)
    let post = try await f.next("/api/agents/t1/1/messages")
    f.store.setDraft("second", for: chatBot)
    let second = try #require(f.store.submit("second", to: chatBot))
    f.store.setDraft("newer draft", for: chatBot)
    held.finish(f.oldPage)
    try await f.next("/api/bots/history").finish(f.emptyFeed)
    await refresh.value
    old.finish(#"{"items":[{"id":3,"kind":"reply","text":"earlier","state":"saved","at_ms":3}],"before":null}"#)
    await older.value
    #expect(f.store.chats["a"]?.lines.map(\.text) == ["earlier", "repeat", "repeat", "second"])
    post.finish(#"{"task_id":11,"queued":true,"started":null}"#, status: 202)
    await first.value
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/agents/t1/1/messages").loseResponse()
    await second.value
    let loaded = Task { await f.store.loadChat(chatBot) }
    try await f.next("/api/workspace").finish(f.workspace)
    try await f.next("/api/history/c/t1/1").finish(#"{"items":[{"id":11,"kind":"task","text":"repeat","state":"sent","at_ms":11},{"id":12,"kind":"task","text":"second","state":"sent","at_ms":12}],"before":11}"#)
    try await f.next("/api/bots/history").finish(f.emptyFeed)
    await loaded.value
    let chat = try #require(f.store.chats["a"])
    #expect(chat.lines.filter { $0.text == "repeat" }.map(\.id) == ["h10", "h11"])
    #expect(chat.lines.first?.text == "earlier")
    #expect(chat.draft == "newer draft")
    #expect(chat.outbox.count == 1 && chat.outbox.first?.text == "second")
    #expect(!chat.canSend("second"), "a successful poll cannot prove whose matching task was accepted after a lost response")
    #expect(f.store.submit("second", to: chatBot) == nil)
}

@MainActor @Test func blockedBeforePostAndLaunchWithoutAcknowledgementPreserveTheDraft() async throws {
    let f = ChatFixture()
    f.store.setDraft("hello", for: chatBot)
    let blocked = try #require(f.store.submit("hello", to: chatBot))
    try await f.next("/api/workspace").finish(#"{"core":"c","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"status":{"state":"blocked"}}],"templates":[]}"#)
    await blocked.value
    #expect(f.store.chats["a"]?.lines.last?.delivery?.label.hasPrefix("Not sent") == true)
    #expect(f.store.chats["a"]?.draft == "hello")
    let launch = try #require(f.store.submit("hello", to: chatBot))
    try await f.next("/api/workspace").finish(#"{"core":"c","agents":[],"templates":[{"name":"codex"}]}"#)
    try await f.next("/api/profiles").finish("[]")
    try await f.next("/api/agents").finish(#"{"address":"t2","created_ms":20}"#, status: 201)
    await launch.value
    #expect(f.store.chats["a"]?.lines.last?.delivery?.label.hasPrefix("Delivery unconfirmed") == true)
    #expect(f.store.chats["a"]?.draft == "hello")
    #expect(f.store.submit("hello", to: chatBot) == nil)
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
    viewport.visibleBottomChanged(false) // first async layout, before landing at bottom
    #expect(viewport.following && !viewport.showsJump)
    viewport.phaseChanged(.interacting, nearBottom: true)
    viewport.visibleBottomChanged(false)
    viewport.phaseChanged(.idle, nearBottom: false)
    #expect(!viewport.following && viewport.showsJump)
    viewport.visibleBottomChanged(false) // append, prepend or a growing last reply
    #expect(!viewport.following)
    viewport.jump()
    #expect(viewport.following && !viewport.showsJump)
    viewport.visibleBottomChanged(true)
    #expect(!viewport.showsJump)
}

@MainActor @Test func cancelledOpenCannotOverwriteANewerOpenOfTheSameBot() async throws {
    let f = ChatFixture()
    let stale = Task { await f.store.loadChat(chatBot) }
    let oldWorkspace = try await f.next("/api/workspace")
    try await f.open()
    oldWorkspace.finish(#"{"core":"c","agents":[],"templates":[]}"#, status: 500)
    await stale.value
    #expect(f.store.chats["a"]?.problem == nil)
    #expect(f.store.chats["a"]?.lines.last?.id == "h10")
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
    let host = UIHostingController(rootView: ChatTranscriptView(chat: chat, loadOlder: {}, answer: { _, _ in }))
    window.rootViewController = host
    window.isHidden = false
    defer { window.isHidden = true; window.rootViewController = nil }

    func scrollView(in view: UIView) -> UIScrollView? {
        if let scroll = view as? UIScrollView { return scroll }
        for child in view.subviews { if let scroll = scrollView(in: child) { return scroll } }
        return nil
    }
    func settledAtBottom() async throws -> Bool {
        for _ in 0..<100 {
            window.layoutIfNeeded()
            if let scroll = scrollView(in: host.view), scroll.contentSize.height > 2 * scroll.bounds.height {
                let distance = scroll.contentSize.height + scroll.adjustedContentInset.bottom - scroll.contentOffset.y - scroll.bounds.height
                if abs(distance) < 4 { return true }
            }
            try await Task.sleep(for: .milliseconds(20))
        }
        return false
    }
    #expect(try await settledAtBottom())
    let growing = HistoryPage.Item(id: 30, kind: "reply", state: "sent", text: String(repeating: "Growing reply\n", count: 120), atMs: 30)
    chat.apply(HistoryPage(items: [growing], before: 30))
    chat.rebuild()
    host.rootView = ChatTranscriptView(chat: chat, loadOlder: {}, answer: { _, _ in })
    try await Task.sleep(for: .milliseconds(100))
    #expect(try await settledAtBottom(), "a reply that grows without changing ID or row count stays followed")
    let scroll = try #require(scrollView(in: host.view))
    scroll.setContentOffset(CGPoint(x: 0, y: scroll.bounds.height * 2), animated: false)
    try await Task.sleep(for: .milliseconds(150))
    let readingAt = scroll.contentOffset.y
    let arrival = HistoryPage.Item(id: 31, kind: "reply", state: "sent", text: "Arrived while reading", atMs: 31)
    chat.apply(HistoryPage(items: [growing, arrival], before: 30))
    host.rootView = ChatTranscriptView(chat: chat, loadOlder: {}, answer: { _, _ in })
    try await Task.sleep(for: .milliseconds(150))
    #expect(abs(scroll.contentOffset.y - readingAt) < 8, "new arrivals preserve the reading offset")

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
