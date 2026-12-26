import Foundation
import Testing
@testable import SwarmHub

private let sseBot = Bot(
    id: "bot-1",
    name: "Jarvis",
    agentName: "jarvis",
    main: true,
    template: "codex",
    model: "",
    instructions: ""
)
private let sseSession = SessionRef(core: "c1", address: "t1", createdMs: 100)

/// Synthetic HTTP/SSE transport for deterministic testing of `SSEClient` and `MobileStore` SSE loops.
private final class SSERequests: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var pending: [SSERequests] = []

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        Self.lock.withLock { Self.pending.append(self) }
    }

    override func stopLoading() {
        Self.lock.withLock { Self.pending.removeAll { $0 === self } }
    }

    static func next(_ path: String, host: String) async throws -> SSERequests {
        for _ in 0..<500 {
            if let found = lock.withLock({
                pending.firstIndex { $0.request.url?.path == path && $0.request.url?.host == host }
                    .map { pending.remove(at: $0) }
            }) {
                return found
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        throw NSError(domain: "Expected SSE request " + path, code: 1)
    }

    func sendHeaders(status: Int = 200, contentType: String = "text/event-stream") {
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": contentType]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
    }

    func sendChunk(_ text: String) {
        client?.urlProtocol(self, didLoad: Data(text.utf8))
    }

    func sendChunk(_ data: Data) {
        client?.urlProtocol(self, didLoad: data)
    }

    func close() {
        client?.urlProtocolDidFinishLoading(self)
    }

    func finishJSON(_ json: String, status: Int = 200) {
        sendHeaders(status: status, contentType: "application/json")
        sendChunk(json)
        close()
    }

    func finishStatus(_ status: Int) {
        sendHeaders(status: status, contentType: "application/json")
        sendChunk(#"{"error":"status \#(status)"}"#)
        close()
    }
}

private func sseFrame(_ event: String, _ json: String, crlf: Bool = false) -> String {
    let nl = crlf ? "\r\n" : "\n"
    return "event: \(event)\(nl)data: \(json)\(nl)\(nl)"
}

@MainActor private struct SSEFixture {
    let host = UUID().uuidString.lowercased() + ".sse.test"
    let store: MobileStore
    let connection: UUID
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [SSERequests.self]
        let sseConfig = SSEClient.makeSessionConfiguration(protocolClasses: [SSERequests.self])
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: "fixture-token")
        api.session = URLSession(configuration: config)
        api.sseSession = URLSession(configuration: sseConfig)
        store = MobileStore(api: api, journalDirectory: directory)
        connection = store.connectionID
    }

    func next(_ path: String) async throws -> SSERequests {
        try await SSERequests.next(path, host: host)
    }
}

// MARK: - SSEParser Tests

@Test func sseParserHandlesSplitMultiByteUTF8AcrossChunkBoundaries() {
    var parser = SSEParser()
    let payload = #"{"id":"d1","text":"Zürich — zażółć gęślą jaźń"}"#
    let wire = Data(sseFrame("draft", payload).utf8)

    // Feed 1 byte at a time so every multi-byte UTF-8 sequence (ü, —, ż, ó, ł, ć, ę, ś, ą, ź, ń)
    // is split right across chunk boundaries.
    var frames: [SSEParser.Frame] = []
    for byte in wire {
        frames.append(contentsOf: parser.feed(Data([byte])))
    }

    #expect(frames == [.event(name: "draft", data: payload)])
    let decoded = AgentSSEEvent.decode(name: "draft", data: payload)
    #expect(decoded == .draft(.init(id: "d1", text: "Zürich — zażółć gęślą jaźń")))
}

@Test func sseParserHandlesCRLFAndLFMultiLineDataHeartbeatsAndUnknownEvents() {
    var parser = SSEParser()
    let wire =
        ": heartbeat\r\n\r\n"
        + "event: custom_future_event\r\n"
        + "data: {\"ignored\":true}\r\n\r\n"
        + "event: multi\n"
        + "data: line one\n"
        + "data: line two\n\n"
        + ": keepalive\n"

    let frames = parser.feed(Data(wire.utf8))
    #expect(frames == [
        .comment("heartbeat"),
        .event(name: "custom_future_event", data: #"{"ignored":true}"#),
        .event(name: "multi", data: "line one\nline two"),
        .comment("keepalive"),
    ])

    // Unknown event names decode to nil and are ignored cleanly.
    #expect(AgentSSEEvent.decode(name: "custom_future_event", data: #"{"ignored":true}"#) == nil)
    #expect(BotSSEEvent.decode(name: "custom_future_event", data: #"{"ignored":true}"#) == nil)
    #expect(BotSSEEvent.decode(name: "checkins", data: #"{"checkins":[]}"#) == nil)
}

@Test func sseClientSessionConfigurationMatchesPersistentSSEContract() {
    let config = SSEClient.makeSessionConfiguration()
    #expect(config.timeoutIntervalForRequest == 45)
    #expect(config.timeoutIntervalForResource == 0)
    #expect(config.waitsForConnectivity == false)
    #expect(config.requestCachePolicy == .reloadIgnoringLocalCacheData)
}

// MARK: - draft_append UTF-8 Byte Offset & Resync Tests

@Test func draftAppendValidatesUTF8ByteOffsetsStrictly() {
    var state = LiveDraftState()
    state.applyDraft(.init(id: "m1", text: "Zürich"))
    // "Zürich" is 6 Unicode scalars / Characters, but 7 UTF-8 bytes ("ü" is 2 bytes).
    #expect(state.applyAppend(id: "m1", offset: 6, text: "!") == false, "character count must fail strict UTF-8 byte validation")
    #expect(state.text == "Zürich")

    #expect(state.applyAppend(id: "m1", offset: 7, text: " żółć") == true)
    #expect(state.text == "Zürich żółć")

    // Wrong draft id must fail and trigger resync.
    #expect(state.applyAppend(id: "m2", offset: state.text.utf8.count, text: "?") == false)
    #expect(state.text == "Zürich żółć")
}

@MainActor @Test func chatSSEResyncsFullDraftOnUTF8OffsetMismatch() async throws {
    let f = SSEFixture()
    let sseTask = Task {
        await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
    }
    defer { sseTask.cancel() }

    // First connection delivers a draft ("Zürich", 7 UTF-8 bytes) and then a bad offset (99).
    let first = try await f.next("/api/agents/t1/100/events")
    first.sendHeaders()
    first.sendChunk(sseFrame("snapshot", #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[],"before":null},"draft":{"id":"d1","text":"Zürich"},"tools":[]}"#))
    first.sendChunk(sseFrame("draft_append", #"{"id":"d1","offset":99,"text":"lost"}"#))

    // Store must force an immediate reconnect to resync the full draft.
    let second = try await f.next("/api/agents/t1/100/events")
    second.sendHeaders()
    second.sendChunk(sseFrame("snapshot", #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[],"before":null},"draft":{"id":"d1","text":"Zürich resynced"},"tools":[]}"#))

    for _ in 0..<200 where f.store.liveDrafts[sseBot.id]?.text != "Zürich resynced" {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.liveDrafts[sseBot.id]?.text == "Zürich resynced")

    sseTask.cancel()
    first.close()
    second.close()
    await sseTask.value
}

// MARK: - Backoff, Delta Catch-up, End Event, and Status Code Handling

@Test func backoffFollowsScheduleAndResetsOnValidFrame() {
    var backoff = SSEBackoff()
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(500))
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(1_000))
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(2_000))
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(4_000))
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(8_000))
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(15_000))
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(15_000))

    backoff.reset()
    #expect(backoff.nextDelay(jitterFraction: 0) == .milliseconds(500))
}

@MainActor private final class TestBox<Value> {
    var value: Value
    init(_ value: Value) { self.value = value }
}

@MainActor @Test func fleetSSEBackoffResetsAfterValidFrameAndAppliesDirectoryApprovalsCards() async throws {
    let f = SSEFixture()
    let recordedDelays = TestBox<[Duration]>([])
    f.store.sseSleep = { delay in
        recordedDelays.value.append(delay)
    }

    let sseTask = Task {
        await f.store.runFleetSSE(in: f.connection)
    }
    defer { sseTask.cancel() }

    // Attempt 1: 500 error -> 0.5s backoff
    try await f.next("/api/bots/events").finishStatus(500)
    // Attempt 2: 500 error -> 1.0s backoff
    try await f.next("/api/bots/events").finishStatus(500)
    // Attempt 3: valid snapshot (resets backoff!) + approvals + cards, then EOF -> 0.5s backoff again!
    let live = try await f.next("/api/bots/events")
    live.sendHeaders()
    live.sendChunk(sseFrame(
        "snapshot",
        #"{"bots":[{"id":"bot-1","name":"Jarvis","agent_name":"jarvis","main":true,"template":"codex","model":"","instructions":"","projects":[],"unread":2,"read_through":0,"latest_session":{"core":"c1","address":"t2","created_ms":200}}],"main":"bot-1","history":{"items":[],"more":false},"last":42,"approvals":[{"id":7,"agent":"jarvis","tool":"Bash","arguments":"{\"command\":\"ls\"}"}],"cards":[]}"#
    ))
    for _ in 0..<200 where !f.store.isFleetSSEConnected || f.store.approvals.count != 1 {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.isFleetSSEConnected == true)
    #expect(f.store.bots.first?.latestSession == SessionRef(core: "c1", address: "t2", createdMs: 200))
    #expect(f.store.approvals.map(\.id) == ["7"])

    // Push incremental approvals update.
    live.sendChunk(sseFrame("approvals", #"{"approvals":[{"id":7,"agent":"jarvis","tool":"Bash"},{"id":8,"agent":"jarvis","tool":"Edit"}]}"#))
    for _ in 0..<200 where f.store.approvals.count != 2 {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.approvals.map(\.id) == ["7", "8"])

    // Drop the stream; reconnect must pass ?after=42 and use reset backoff (~0.5s, NOT 2.0s).
    live.close()
    let reconnect = try await f.next("/api/bots/events")
    #expect(reconnect.request.url?.query == "after=42")
    #expect(recordedDelays.value.count == 3)
    #expect(recordedDelays.value[0] < .seconds(1))
    #expect(recordedDelays.value[1] >= .seconds(1))
    #expect(recordedDelays.value[2] < .seconds(1), "backoff must reset after receiving a valid SSE frame")

    sseTask.cancel()
    reconnect.close()
    await sseTask.value
}

@MainActor @Test func chatSSEUsesAfterDeltaCatchUpWithoutDuplicates() async throws {
    let f = SSEFixture()
    f.store.sseSleep = { _ in }

    // Seed initial history up to id=10.
    let initialLoad = Task { await f.store.loadChat(sseBot, in: f.connection) }
    try await f.next("/api/workspace").finishJSON(#"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"live","created_ms":100}],"templates":[]}"#)
    try await f.next("/api/history/c1/t1/100").finishJSON(#"{"items":[{"id":10,"kind":"task","state":"sent","text":"Hello","at_ms":1000}],"before":null}"#)
    await initialLoad.value

    let sseTask = Task {
        await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
    }
    defer { sseTask.cancel() }

    let conn1 = try await f.next("/api/agents/t1/100/events")
    #expect(conn1.request.url?.query == "after=10")
    conn1.sendHeaders()
    // Snapshot overlaps id=10 and adds id=11; live history event adds id=12 and repeats id=11.
    conn1.sendChunk(sseFrame(
        "snapshot",
        #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[{"id":10,"kind":"task","state":"sent","text":"Hello","at_ms":1000},{"id":11,"kind":"reply","state":"received","text":"Hi there","at_ms":1001}],"before":null},"draft":null,"tools":[]}"#
    ))
    conn1.sendChunk(sseFrame("history", #"{"id":11,"kind":"reply","state":"received","text":"Hi there","at_ms":1001}"#))
    conn1.sendChunk(sseFrame("history", #"{"id":12,"kind":"task","state":"sent","text":"Next","at_ms":1002}"#))
    conn1.close()

    // Reconnect must advance after=12.
    let conn2 = try await f.next("/api/agents/t1/100/events")
    #expect(conn2.request.url?.query == "after=12")
    let ids = f.store.chats[sseBot.id]?.lines.map(\.id) ?? []
    #expect(ids == ["h10", "h11", "h12"], "delta catch-up and history upserts must never duplicate rows")

    sseTask.cancel()
    conn2.close()
    await sseTask.value
}

@MainActor @Test func chatSSEEndEventTriggersIdentityRefreshAndFinalLoadChat() async throws {
    let f = SSEFixture()
    // Seed session so refreshChatIdentity runs against existing session.
    let initialLoad = Task { await f.store.loadChat(sseBot, in: f.connection) }
    try await f.next("/api/workspace").finishJSON(#"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"live","created_ms":100}],"templates":[]}"#)
    try await f.next("/api/history/c1/t1/100").finishJSON(#"{"items":[{"id":10,"kind":"task","state":"sent","text":"Start","at_ms":1000}],"before":null}"#)
    await initialLoad.value

    let sseTask = Task {
        await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
    }

    let stream = try await f.next("/api/agents/t1/100/events")
    stream.sendHeaders()
    stream.sendChunk(sseFrame("snapshot", #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[],"before":null},"draft":null,"tools":[]}"#))
    stream.sendChunk(sseFrame("end", #"{"reason":"ended"}"#))
    stream.close()

    // `end` must trigger refreshChatIdentity (/api/workspace) and one final loadChat (/api/history/...).
    try await f.next("/api/workspace").finishJSON(#"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"finished","created_ms":100}],"templates":[]}"#)
    try await f.next("/api/history/c1/t1/100").finishJSON(#"{"items":[{"id":11,"kind":"reply","state":"received","text":"Final reply","at_ms":1005}],"before":null}"#)

    await sseTask.value
    #expect(f.store.isChatSSEConnected(for: sseBot.id) == false)
    #expect(f.store.chats[sseBot.id]?.lines.last?.text == "Final reply")
}

@MainActor @Test func sseStopsOn401And403AndFallsBackToPollingOn404And429() async throws {
    for status in [401, 403, 404, 429] {
        let f = SSEFixture()
        let sleepCount = TestBox(0)
        f.store.sseSleep = { _ in sleepCount.value += 1 }

        let fleetTask = Task { await f.store.runFleetSSE(in: f.connection) }
        try await f.next("/api/bots/events").finishStatus(status)
        await fleetTask.value
        #expect(f.store.isFleetSSEConnected == false)
        #expect(sleepCount.value == 0, "status \(status) must not spin-retry fleet SSE")

        let chatTask = Task { await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection) }
        try await f.next("/api/agents/t1/100/events").finishStatus(status)
        await chatTask.value
        #expect(f.store.isChatSSEConnected(for: sseBot.id) == false)
        #expect(sleepCount.value == 0, "status \(status) must not spin-retry chat SSE")
    }

    #expect(SSEErrorAction.classify(WorkspaceAPI.Failure.unauthorized) == .stop)
    #expect(SSEErrorAction.classify(WorkspaceAPI.Failure.forbidden) == .stop)
    #expect(SSEErrorAction.classify(WorkspaceAPI.Failure.http(404, "Not found")) == .degradeToPolling)
    #expect(SSEErrorAction.classify(WorkspaceAPI.Failure.http(429, "Busy")) == .degradeToPolling)
    #expect(SSEErrorAction.classify(WorkspaceAPI.Failure.http(503, "Unavailable")) == .retry)
}

@Test func toolCallDecodesWithOmittedFinishedAndFailedFlags() throws {
    let minimalTool = AgentSSEEvent.decode(
        name: "tool",
        data: #"{"seq":1,"tool":"Bash","detail":"ls"}"#
    )
    #expect(minimalTool == .tool(.init(
        seq: 1,
        tool: "Bash",
        detail: "ls",
        finished: false,
        failed: false,
        startedMs: nil,
        completedMs: nil
    )))

    let finishedOnly = AgentSSEEvent.decode(
        name: "tool",
        data: #"{"seq":2,"tool":"Read","finished":true,"started_ms":100,"completed_ms":250}"#
    )
    #expect(finishedOnly == .tool(.init(
        seq: 2,
        tool: "Read",
        detail: nil,
        finished: true,
        failed: false,
        startedMs: 100,
        completedMs: 250
    )))

    let failedOnly = AgentSSEEvent.decode(
        name: "tool",
        data: #"{"seq":3,"tool":"Write","failed":true}"#
    )
    #expect(failedOnly == .tool(.init(
        seq: 3,
        tool: "Write",
        detail: nil,
        finished: false,
        failed: true
    )))

    let snapshot = AgentSSEEvent.decode(
        name: "snapshot",
        data: #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[],"before":null},"draft":null,"tools":[{"seq":4,"tool":"Edit","detail":"ChatView.swift"}]}"#
    )
    guard case .snapshot(let decodedSnapshot) = snapshot else {
        Issue.record("Expected snapshot event to decode when tool omits finished/failed")
        return
    }
    #expect(decodedSnapshot.tools == [.init(
        seq: 4,
        tool: "Edit",
        detail: "ChatView.swift",
        finished: false,
        failed: false
    )])
}

@MainActor @Test func chatSSEConsecutiveDraftOffsetMismatchesBackOffAfterFirstImmediateResync() async throws {
    let f = SSEFixture()
    let recordedDelays = TestBox<[Duration]>([])
    f.store.sseSleep = { delay in
        recordedDelays.value.append(delay)
    }

    let sseTask = Task {
        await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
    }
    defer { sseTask.cancel() }

    let snapshotJSON = #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[],"before":null},"draft":{"id":"d1","text":"abc"},"tools":[]}"#
    let badAppendJSON = #"{"id":"d1","offset":99,"text":"lost"}"#

    // 1st consecutive mismatch -> immediate 0ms resync (no sseSleep).
    let conn1 = try await f.next("/api/agents/t1/100/events")
    conn1.sendHeaders()
    conn1.sendChunk(sseFrame("snapshot", snapshotJSON))
    conn1.sendChunk(sseFrame("draft_append", badAppendJSON))

    let conn2 = try await f.next("/api/agents/t1/100/events")
    #expect(recordedDelays.value.isEmpty, "first draft offset mismatch must resync immediately")

    // 2nd consecutive mismatch -> must back off (~0.5s), NOT spin at 0ms.
    conn2.sendHeaders()
    conn2.sendChunk(sseFrame("snapshot", snapshotJSON))
    conn2.sendChunk(sseFrame("draft_append", badAppendJSON))

    let conn3 = try await f.next("/api/agents/t1/100/events")
    #expect(recordedDelays.value.count == 1)
    #expect(recordedDelays.value[0] >= .milliseconds(500))
    #expect(recordedDelays.value[0] < .seconds(1))

    // 3rd consecutive mismatch -> must keep advancing exponential backoff (~1.0s).
    conn3.sendHeaders()
    conn3.sendChunk(sseFrame("snapshot", snapshotJSON))
    conn3.sendChunk(sseFrame("draft_append", badAppendJSON))

    let conn4 = try await f.next("/api/agents/t1/100/events")
    #expect(recordedDelays.value.count == 2)
    #expect(recordedDelays.value[1] >= .seconds(1))

    // A healthy draft_append resets consecutiveDraftResyncs so a later mismatch gets 1 immediate resync again.
    conn4.sendHeaders()
    conn4.sendChunk(sseFrame("snapshot", snapshotJSON))
    conn4.sendChunk(sseFrame("draft_append", #"{"id":"d1","offset":3,"text":"def"}"#))
    for _ in 0..<200 where f.store.liveDrafts[sseBot.id]?.text != "abcdef" {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.liveDrafts[sseBot.id]?.text == "abcdef")

    conn4.sendChunk(sseFrame("draft_append", badAppendJSON))
    let conn5 = try await f.next("/api/agents/t1/100/events")
    #expect(recordedDelays.value.count == 2, "healthy draft_append must reset consecutive resync backoff")

    sseTask.cancel()
    conn1.close()
    conn2.close()
    conn3.close()
    conn4.close()
    conn5.close()
    await sseTask.value
}

@MainActor @Test func chatSSEClearsLiveDraftAndLiveToolsOnExit() async throws {
    let liveSnapshot = #"{"core":"c1","address":"t1","created_ms":100,"history":{"items":[],"before":null},"draft":{"id":"d1","text":"Streaming..."},"tools":[{"seq":1,"tool":"Bash","detail":"ls"}]}"#

    // 1. Degrade to polling (404) and auth stop (401) must clear stale draft and tools on exit.
    for status in [404, 401] {
        let f = SSEFixture()
        f.store.sseSleep = { _ in }
        let sseTask = Task {
            await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
        }

        let conn1 = try await f.next("/api/agents/t1/100/events")
        conn1.sendHeaders()
        conn1.sendChunk(sseFrame("snapshot", liveSnapshot))
        for _ in 0..<200 where f.store.liveDrafts[sseBot.id] == nil || f.store.liveTools[sseBot.id] == nil {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(f.store.liveDrafts[sseBot.id]?.text == "Streaming...")
        #expect(f.store.liveTools[sseBot.id]?.count == 1)

        conn1.close()
        try await f.next("/api/agents/t1/100/events").finishStatus(status)
        await sseTask.value
        #expect(f.store.liveDrafts[sseBot.id] == nil, "status \(status) exit must clear stale liveDraft")
        #expect(f.store.liveTools[sseBot.id] == nil, "status \(status) exit must clear stale liveTools")
        #expect(f.store.isChatSSEConnected(for: sseBot.id) == false)
    }

    // 2. Cancellation must clear stale draft and tools on exit.
    do {
        let f = SSEFixture()
        let sseTask = Task {
            await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
        }

        let conn = try await f.next("/api/agents/t1/100/events")
        conn.sendHeaders()
        conn.sendChunk(sseFrame("snapshot", liveSnapshot))
        for _ in 0..<200 where f.store.liveDrafts[sseBot.id] == nil || f.store.liveTools[sseBot.id] == nil {
            try await Task.sleep(for: .milliseconds(10))
        }

        sseTask.cancel()
        conn.close()
        await sseTask.value
        #expect(f.store.liveDrafts[sseBot.id] == nil)
        #expect(f.store.liveTools[sseBot.id] == nil)
    }

    // 3. Session rotation must clear stale draft and tools when the superseded stream exits.
    do {
        let f = SSEFixture()
        let initialLoad = Task { await f.store.loadChat(sseBot, in: f.connection) }
        try await f.next("/api/workspace").finishJSON(#"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"live","created_ms":100}],"templates":[]}"#)
        try await f.next("/api/history/c1/t1/100").finishJSON(#"{"items":[],"before":null}"#)
        await initialLoad.value

        let sseTask = Task {
            await f.store.runChatSSE(for: sseBot, session: sseSession, in: f.connection)
        }

        let conn = try await f.next("/api/agents/t1/100/events")
        conn.sendHeaders()
        conn.sendChunk(sseFrame("snapshot", liveSnapshot))
        for _ in 0..<200 where f.store.liveDrafts[sseBot.id] == nil || f.store.liveTools[sseBot.id] == nil {
            try await Task.sleep(for: .milliseconds(10))
        }

        // Rotate session to t2/200 and nudge the old SSE stream so it observes the session mismatch and exits.
        let rotate = Task { await f.store.refreshChatIdentity(sseBot, in: f.connection, allowProfilesFallback: false) }
        try await f.next("/api/workspace").finishJSON(#"{"core":"c1","agents":[{"address":"t2","name":"jarvis","state":"live","created_ms":200}],"templates":[]}"#)
        try await f.next("/api/history/c1/t2/200").finishJSON(#"{"items":[],"before":null}"#)
        await rotate.value

        conn.sendChunk(": heartbeat\n\n")
        conn.close()
        await sseTask.value
        #expect(f.store.liveDrafts[sseBot.id] == nil)
        #expect(f.store.liveTools[sseBot.id] == nil)
    }
}

@MainActor @Test func fleetSSEEmptyCardsEventClearsPriorCardClosures() async throws {
    let f = SSEFixture()
    let choicePage = """
    {"items":[{"id":20,"kind":"reply","state":"sent","text":"Ready?\\n\\n```choices\\nShip Jarvis?\\n- Yes\\n- No\\n```","at_ms":1000}],"before":null}
    """
    let initialLoad = Task { await f.store.loadChat(sseBot, in: f.connection) }
    try await f.next("/api/workspace").finishJSON(#"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"live","created_ms":100}],"templates":[]}"#)
    try await f.next("/api/history/c1/t1/100").finishJSON(choicePage)
    await initialLoad.value
    #expect(f.store.chats[sseBot.id]?.choiceState(for: "h20") == .open(error: nil))

    let sseTask = Task {
        await f.store.runFleetSSE(in: f.connection)
    }
    defer { sseTask.cancel() }

    let stream = try await f.next("/api/bots/events")
    stream.sendHeaders()
    stream.sendChunk(sseFrame(
        "snapshot",
        #"{"bots":[{"id":"bot-1","name":"Jarvis","agent_name":"jarvis","main":true,"template":"codex","model":"","instructions":"","projects":[],"unread":0,"read_through":0}],"main":"bot-1","history":{"items":[],"more":false},"last":1,"approvals":[],"cards":[{"id":1,"bot":"bot-1","journal":20,"card":0,"state":"withdrawn","reason":"Withdrawn","asked_ms":1000}]}"#
    ))
    for _ in 0..<200 where f.store.chats[sseBot.id]?.choiceState(for: "h20") != .closed(reason: "Withdrawn") {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.chats[sseBot.id]?.choiceState(for: "h20") == .closed(reason: "Withdrawn"))

    // An empty `cards` event must not be early-returned; prior closures must clear immediately.
    stream.sendChunk(sseFrame("cards", #"{"cards":[]}"#))
    for _ in 0..<200 where f.store.chats[sseBot.id]?.choiceState(for: "h20") != .open(error: nil) {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.chats[sseBot.id]?.choiceState(for: "h20") == .open(error: nil))

    sseTask.cancel()
    stream.close()
    await sseTask.value
}

@MainActor @Test func fleetSSEKeepsFastPresenceAndHelpersCadenceWhileBotListIsVisible() async throws {
    // 1. Cadence policy: Fleet SSE connected + BotListView visible (!isChatOpen) stays at 10s
    //    for presence/helpers instead of going stale for 45s, and promotes to full reconciliation at 45s.
    let step0 = MobileStore.nextPeriodicRefresh(
        isFleetSSEConnected: true,
        isChatOpen: false,
        failuresInARow: 0,
        secondsSinceFullRefresh: 0
    )
    #expect(step0 == .init(intervalSeconds: 10, kind: .presenceAndHelpers))

    let step30 = MobileStore.nextPeriodicRefresh(
        isFleetSSEConnected: true,
        isChatOpen: false,
        failuresInARow: 0,
        secondsSinceFullRefresh: 30
    )
    #expect(step30 == .init(intervalSeconds: 10, kind: .presenceAndHelpers))

    let step40 = MobileStore.nextPeriodicRefresh(
        isFleetSSEConnected: true,
        isChatOpen: false,
        failuresInARow: 0,
        secondsSinceFullRefresh: 40
    )
    #expect(step40 == .init(intervalSeconds: 10, kind: .full))

    // Failed full refresh under Fleet SSE must retry .full promptly at 5s instead of stalling ~45s on .presenceAndHelpers.
    let retryStep = MobileStore.nextPeriodicRefresh(
        isFleetSSEConnected: true,
        isChatOpen: false,
        failuresInARow: 1,
        secondsSinceFullRefresh: 0
    )
    #expect(retryStep == .init(intervalSeconds: 5, kind: .full))

    let retryMidStep = MobileStore.nextPeriodicRefresh(
        isFleetSSEConnected: true,
        isChatOpen: false,
        failuresInARow: 2,
        secondsSinceFullRefresh: 10
    )
    #expect(retryMidStep == .init(intervalSeconds: 5, kind: .full))

    // While ChatView is open under live SSE, stay on 45s lightweight reconciliation (Chat SSE owns the active chat).
    let chatStep = MobileStore.nextPeriodicRefresh(
        isFleetSSEConnected: true,
        isChatOpen: true,
        failuresInARow: 0,
        secondsSinceFullRefresh: 0
    )
    #expect(chatStep == .init(intervalSeconds: 45, kind: .lightweight))

    // 2. Behavioral verification: refreshPresenceAndHelpers updates workspace working state and helperLists
    //    without redundantly polling /api/bots or /api/approvals.
    let f = SSEFixture()
    let sseTask = Task {
        await f.store.runFleetSSE(in: f.connection)
    }
    defer { sseTask.cancel() }

    let stream = try await f.next("/api/bots/events")
    stream.sendHeaders()
    stream.sendChunk(sseFrame(
        "snapshot",
        #"{"bots":[{"id":"bot-1","name":"Jarvis","agent_name":"jarvis","main":true,"template":"codex","model":"","instructions":"","projects":[],"unread":0,"read_through":0}],"main":"bot-1","history":{"items":[],"more":false},"last":1,"approvals":[],"cards":[]}"#
    ))
    for _ in 0..<200 where !f.store.isFleetSSEConnected || f.store.bots.isEmpty {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(f.store.isFleetSSEConnected == true)
    #expect(f.store.activity(of: sseBot) == .idle)
    #expect(f.store.helperLists[sseBot.id] == nil)

    let presenceTask = Task {
        await f.store.refreshPresenceAndHelpers(in: f.connection)
    }
    try await f.next("/api/workspace").finishJSON(
        #"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"live","created_ms":100,"status":{"state":"working"}}],"templates":[]}"#
    )
    try await f.next("/api/agents/t1/100/helpers").finishJSON(
        #"{"core":"c1","parent":{"address":"t1","created_ms":100},"helpers":[{"address":"h1","created_ms":200,"name":"worker","state":"live","status":{"state":"working"},"answered":false}]}"#
    )
    await presenceTask.value

    #expect(f.store.activity(of: sseBot) == .working)
    #expect(f.store.helperLists[sseBot.id]?.helpers.map(\.name) == ["worker"])

    sseTask.cancel()
    stream.close()
    await sseTask.value
}

@MainActor @Test func refreshPresenceAndHelpersDoesNotClobberNewerHelperListsFromConcurrentFullRefresh() async throws {
    let f = SSEFixture()
    f.store.bots = [sseBot]

    // Start presence/helpers refresh and hold its /helpers request open while a concurrent full refresh completes.
    let presenceTask = Task {
        await f.store.refreshPresenceAndHelpers(in: f.connection)
    }
    try await f.next("/api/workspace").finishJSON(
        #"{"core":"c1","agents":[{"address":"t1","name":"jarvis","state":"live","created_ms":100,"status":{"state":"working"}}],"templates":[]}"#
    )
    let staleHelpersRequest = try await f.next("/api/agents/t1/100/helpers")

    // Run a concurrent full refresh that produces a newer workspace + helperLists (advancing workspaceGeneration).
    let fullRefreshTask = Task {
        await f.store.refresh(in: f.connection)
    }
    try await f.next("/api/bots").finishJSON(
        #"{"bots":[{"id":"bot-1","name":"Jarvis","agent_name":"jarvis","main":true,"template":"codex","model":"","instructions":"","projects":[],"unread":0,"read_through":0}],"main":"bot-1"}"#
    )
    try await f.next("/api/approvals").finishJSON(#"{"pending":[]}"#)
    try await f.next("/api/email-drafts/pending").finishStatus(404)
    try await f.next("/api/vault/requests").finishStatus(404)
    try await f.next("/api/bots/history").finishJSON(#"{"items":[],"more":false}"#)
    try await f.next("/api/workspace").finishJSON(
        #"{"core":"c1","agents":[{"address":"t2","name":"jarvis","state":"live","created_ms":200,"status":{"state":"working"}}],"templates":[]}"#
    )
    try await f.next("/api/app/layout").finishStatus(404)
    try await f.next("/api/browser-box/bot").finishStatus(404)
    try await f.next("/api/fleet/todos").finishStatus(404)
    try await f.next("/api/agents/t2/200/helpers").finishJSON(
        #"{"core":"c1","parent":{"address":"t2","created_ms":200},"helpers":[{"address":"h2","created_ms":300,"name":"fresh-worker","state":"live","status":{"state":"working"},"answered":false}]}"#
    )
    await fullRefreshTask.value

    #expect(f.store.workspace?.agents.first?.address == "t2")
    #expect(f.store.helperLists[sseBot.id]?.helpers.map(\.name) == ["fresh-worker"])

    // Now release the stale /helpers response from the earlier refreshPresenceAndHelpers call.
    staleHelpersRequest.finishJSON(
        #"{"core":"c1","parent":{"address":"t1","created_ms":100},"helpers":[{"address":"h1","created_ms":200,"name":"stale-worker","state":"live","status":{"state":"working"},"answered":false}]}"#
    )
    await presenceTask.value

    // Stale wsGeneration must skip writing both workspace and helperLists.
    #expect(f.store.workspace?.agents.first?.address == "t2")
    #expect(f.store.helperLists[sseBot.id]?.helpers.map(\.name) == ["fresh-worker"])
}
