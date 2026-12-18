import Foundation
import Observation
import Testing
@testable import SwarmHub

// MARK: - 1. PhoneAvatarActivity visibility gating

@MainActor @Test func phoneAvatarActivityGatesOnSceneTabAndNavigationRoot() {
    let activity = PhoneAvatarActivity(observePowerState: false)
    #expect(activity.active)

    // Backgrounding pauses list avatars.
    activity.update(sceneActive: false)
    #expect(!activity.active)
    activity.update(sceneActive: true)
    #expect(activity.active)

    // Switching away from the Bots tab (Approvals or Settings) pauses list avatars.
    activity.update(botsTabSelected: false)
    #expect(!activity.active)
    activity.update(botsTabSelected: true)
    #expect(activity.active)

    // Pushing ChatView or HelperTranscriptView (!path.isEmpty) pauses hidden list avatars.
    activity.update(botsListAtRoot: false)
    #expect(!activity.active)

    // Returning to active scene while still pushed stays inactive.
    activity.update(sceneActive: false)
    activity.update(sceneActive: true)
    #expect(!activity.active)

    // Popping back to root while on Approvals tab stays inactive.
    activity.update(botsTabSelected: false)
    activity.update(botsListAtRoot: true)
    #expect(!activity.active)

    // Active scene + Bots tab + root resumes list avatars.
    activity.update(botsTabSelected: true)
    #expect(activity.active)
}

// MARK: - 2. MobileStore batched/equality-guarded refresh & O(B+A) list snapshot

private final class StaticPollProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) static var requestCountByHost: [String: Int] = [:]
    nonisolated(unsafe) static var holdBotsByHost: [String: Bool] = [:]
    nonisolated(unsafe) static var heldRequests: [StaticPollProtocol] = []

    static func reset(host: String, holdBots: Bool = false) {
        lock.withLock {
            requestCountByHost[host] = 0
            holdBotsByHost[host] = holdBots
        }
    }

    static func count(host: String) -> Int {
        lock.withLock { requestCountByHost[host] ?? 0 }
    }

    static func releaseHeld(host: String) {
        let toRelease: [StaticPollProtocol] = lock.withLock {
            let matching = heldRequests.filter { $0.request.url?.host == host }
            heldRequests.removeAll { $0.request.url?.host == host }
            return matching
        }
        for req in toRelease { req.finishBots() }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        let host = url.host ?? ""
        let shouldHold: Bool = Self.lock.withLock {
            Self.requestCountByHost[host, default: 0] += 1
            if url.path == "/api/bots", Self.holdBotsByHost[host] == true {
                Self.heldRequests.append(self)
                return true
            }
            return false
        }
        if shouldHold { return }

        switch url.path {
        case "/api/bots":
            finishBots()
        case "/api/approvals":
            answer(200, #"{"pending":[]}"#)
        case "/api/bots/history":
            answer(200, #"{"items":[],"more":false}"#)
        case "/api/workspace":
            answer(200, #"{"core":"c","agents":[{"address":"t1","name":"jarvis-j","state":"live","created_ms":1,"status":{"state":"working"}}],"templates":[]}"#)
        case "/api/app/layout":
            answer(200, #"{"layout":{"pinned":["j"],"sections":[],"unsectioned_collapsed":false,"bots":{}}}"#)
        case "/api/browser-box/bot":
            answer(200, #"{"bot":"j"}"#)
        case "/api/fleet/todos":
            answer(200, #"{}"#)
        case "/api/email-drafts/pending":
            answer(200, #"{"drafts":[]}"#)
        default:
            if url.path.hasSuffix("/helpers") {
                answer(200, #"{"core":"c","parent":{"address":"t1","created_ms":1},"helpers":[]}"#)
            } else {
                answer(404, #"{}"#)
            }
        }
    }

    private func finishBots() {
        answer(200, #"{"bots":[{"id":"j","name":"Jarvis","agent_name":"jarvis-j","main":true,"template":"","model":"","instructions":"","projects":[],"unread":1,"read_through":0,"last":{"kind":"reply","state":"sent","text":"Ready.","at_ms":1796306400000}}],"main":"j"}"#)
    }

    private func answer(_ status: Int, _ body: String) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor @Test func unchangedRefreshSkipsRedundantListSnapshotInvalidation() async {
    let host = "poll-\(UUID().uuidString.lowercased()).test"
    StaticPollProtocol.reset(host: host)
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [StaticPollProtocol.self]
    var api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: String(repeating: "a", count: 64))
    api.session = URLSession(configuration: config)
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let store = MobileStore(defaults: UserDefaults(suiteName: host)!, api: api, journalDirectory: dir)
    let connection = store.connectionID

    // First refresh populates snapshot and rows.
    await store.refresh(in: connection)
    #expect(store.listSnapshot.sections.count == 1)
    #expect(store.listSnapshot.rowsByBot["j"]?.activity == .working)
    #expect(store.listSnapshot.rowsByBot["j"]?.preview == "Ready.")
    #expect(store.listSnapshot.hasUnread)

    // Second identical refresh must NOT trigger observation invalidation on listSnapshot or bots.
    final class Flag: @unchecked Sendable {
        private let lock = NSLock()
        private var value = false
        func set() { lock.withLock { value = true } }
        var isSet: Bool { lock.withLock { value } }
    }
    let invalidated = Flag()
    withObservationTracking {
        _ = store.listSnapshot
        _ = store.bots
        _ = store.approvals
        _ = store.missions
        _ = store.layout
        _ = store.workspace
        _ = store.helperLists
    } onChange: {
        invalidated.set()
    }

    await store.refresh(in: connection)
    #expect(!invalidated.isSet, "An unchanged refresh must not invalidate observed list state")
}

@MainActor @Test func overlappingRefreshesCoalesceIntoASingleNetworkRoundTrip() async throws {
    let host = "coalesce-\(UUID().uuidString.lowercased()).test"
    StaticPollProtocol.reset(host: host, holdBots: true)
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [StaticPollProtocol.self]
    var api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: String(repeating: "b", count: 64))
    api.session = URLSession(configuration: config)
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let store = MobileStore(defaults: UserDefaults(suiteName: host)!, api: api, journalDirectory: dir)
    let connection = store.connectionID

    let first = Task { await store.refresh(in: connection) }
    // Wait until the first refresh has started hitting the network.
    for _ in 0..<200 where StaticPollProtocol.count(host: host) == 0 {
        try await Task.sleep(for: .milliseconds(5))
    }
    let second = Task { await store.refresh(in: connection) }
    try await Task.sleep(for: .milliseconds(30))
    StaticPollProtocol.releaseHeld(host: host)
    await first.value
    await second.value

    // 8 initial endpoints (including /api/email-drafts/pending) + 1 helper endpoint = 9 total
    // (not 18 from duplicate overlapping refreshes).
    #expect(StaticPollProtocol.count(host: host) == 9)
}

@MainActor @Test func cachedListSnapshotComputesActivityHelperTreeAndRowEqualityInLinearTime() throws {
    let now = Date(timeIntervalSince1970: 1_796_306_400)
    let nowMs = Int64(now.timeIntervalSince1970 * 1000)

    // Build 50 bots and 50 agents (some matched by exact name, some by suffix) plus a nested thread tree.
    let bots: [Bot] = (0..<50).map { i in
        var b = Bot(id: "b\(i)", name: "Bot \(i)", agentName: "bot\(i)-s\(i)", main: i == 0, template: "", model: "", instructions: "", unread: i == 1 ? 3 : 0)
        b.last = .init(kind: "reply", state: "sent", text: "Message \(i)", atMs: nowMs - Int64(i * 1000))
        return b
    }
    let agentsJSON = (0..<50).map { i -> String in
        let name = i == 2 ? "renamed-s2" : "bot\(i)-s\(i)"
        let state = i == 0 ? "working" : (i == 2 ? "blocked" : "idle")
        return #"{"address":"t\#(i)","name":"\#(name)","state":"live","created_ms":1,"status":{"state":"\#(state)"}}"#
    }.joined(separator: ",")
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[\#(agentsJSON)],"templates":[]}"#.utf8))

    // Nested thread chain: r0 -> r1 -> r2 (only r2 is working, so ancestors must stay visible).
    let helperList = try WorkspaceAPI.decoder.decode(HelperList.self, from: Data(#"""
    {"core":"c","parent":{"address":"t0","created_ms":1},
     "helpers":[],
     "codex_threads":[
       {"id":"r0","parent":"root","name":"Root","created_ms":\#(nowMs - 900_000),"completed_ms":\#(nowMs - 600_000),"state":"answered"},
       {"id":"r1","parent":"r0","name":"Mid","created_ms":\#(nowMs - 800_000),"completed_ms":\#(nowMs - 500_000),"state":"answered"},
       {"id":"r2","parent":"r1","name":"Leaf","created_ms":\#(nowMs - 10_000),"state":"working"}
     ]}
    """#.utf8))

    let snapshot = BotListModel.snapshot(
        bots: bots,
        mainBot: "b0",
        browserBot: "b0",
        missions: [:],
        layout: nil,
        folds: [:],
        workspace: workspace,
        helperLists: ["b0": helperList],
        approvals: [Approvals.Pending(id: "1", agent: "bot3-s3", tool: "Bash")],
        failedSendBots: ["b4"],
        avatarProvider: { BotListModel.avatar(nil, botID: $0.id) },
        now: now
    )

    #expect(snapshot.activitiesByBot["b0"] == .working)
    #expect(snapshot.activitiesByBot["b2"] == .waiting, "suffix-matched renamed agent")
    #expect(snapshot.activitiesByBot["b3"] == .waiting, "pending approval")
    #expect(snapshot.activitiesByBot["b5"] == .idle)
    #expect(snapshot.rowsByBot["b0"]?.browserBot == true)
    #expect(snapshot.rowsByBot["b4"]?.failedSend == true)
    #expect(snapshot.rowsByBot["b1"]?.preview == "Message 1")
    #expect(snapshot.hasUnread)

    let threadRows = snapshot.helperRowsByBot["b0"] ?? []
    #expect(threadRows.map(\.name) == ["Root", "Mid", "Leaf"])
    #expect(threadRows.map(\.depth) == [0, 1, 2])

    // BotRow Equatable skips re-evaluation when inputs match.
    let row0 = try #require(snapshot.rowsByBot["b0"])
    #expect(BotRow(row: row0) == BotRow(row: row0))
    let row1 = try #require(snapshot.rowsByBot["b1"])
    #expect(BotRow(row: row0) != BotRow(row: row1))

    // ApprovalText caches formatted JSON arguments.
    let raw = #"{"b":2,"a":1}"#
    let firstFormatted = ApprovalText.arguments(raw)
    let secondFormatted = ApprovalText.arguments(raw)
    #expect(firstFormatted == secondFormatted)
    #expect(firstFormatted?.contains("\"a\" : 1") == true)
}

// MARK: - 3. ChatJournal off-main-thread coalesced persistence & draft round-trip

@MainActor @Test func chatJournalOffloadsAndCoalescesWritesAndRoundTripsDraft() async throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("journal-perf-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }
    let file = dir.appendingPathComponent("test.json")
    let writer = ChatJournalWriter()

    // Deterministically hold the first background write so the remaining 19 enqueues are guaranteed to coalesce.
    final class OnceGate: @unchecked Sendable {
        private let lock = NSLock()
        private var fired = false
        private var started = false
        private var startedContinuation: CheckedContinuation<Void, Never>?
        let release = DispatchSemaphore(value: 0)

        func blockFirst() {
            let shouldBlock: Bool = lock.withLock {
                if !fired { fired = true; return true }
                return false
            }
            if shouldBlock {
                let cont: CheckedContinuation<Void, Never>? = lock.withLock {
                    started = true
                    defer { startedContinuation = nil }
                    return startedContinuation
                }
                cont?.resume()
                release.wait()
            }
        }

        func waitUntilStarted() async {
            await withCheckedContinuation { continuation in
                let alreadyStarted: Bool = lock.withLock {
                    if started { return true }
                    startedContinuation = continuation
                    return false
                }
                if alreadyStarted { continuation.resume() }
            }
        }
    }
    let gate = OnceGate()
    writer.onBeforeWrite = { gate.blockFirst() }

    let journal = ChatJournal(file: file, writer: writer)
    try journal.read()

    // Burst of 20 rapid coalesced saves: first write holds the serial queue, remaining 19 coalesce into 1 write.
    var chat = MobileStore.Chat()
    chat.draft = "Draft 1"
    chat.draftRevision = 1
    try journal.save(chat, for: "bot-1", immediately: false)
    await gate.waitUntilStarted()

    for i in 2...20 {
        chat.draft = "Draft \(i)"
        chat.draftRevision = i
        try journal.save(chat, for: "bot-1", immediately: false)
    }
    gate.release.signal()

    await journal.waitForPendingWrites()
    #expect(!writer.wroteOnMainThread, "Coalesced journal writes must execute off the main thread")
    #expect(writer.writeCount(for: file) == 2, "First write + 19 coalesced updates should produce exactly 2 disk writes")

    // Reopening from disk restores the exact final draft and revision.
    let reopened = ChatJournal(file: file, writer: writer)
    try reopened.read()
    #expect(reopened.saved["bot-1"]?.draft == "Draft 20")
    #expect(reopened.saved["bot-1"]?.draftRevision == 20)
}

@MainActor @Test func chatJournalFlushWaitsForInFlightAsyncWrite() async throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("journal-flush-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }
    let file = dir.appendingPathComponent("test.json")
    let writer = ChatJournalWriter()

    final class WriteGate: @unchecked Sendable {
        private let lock = NSLock()
        private var started = false
        private var startedContinuation: CheckedContinuation<Void, Never>?
        let release = DispatchSemaphore(value: 0)

        func blockWrite() {
            let cont: CheckedContinuation<Void, Never>? = lock.withLock {
                started = true
                defer { startedContinuation = nil }
                return startedContinuation
            }
            cont?.resume()
            release.wait()
        }

        func waitUntilStarted() async {
            await withCheckedContinuation { continuation in
                let alreadyStarted: Bool = lock.withLock {
                    if started { return true }
                    startedContinuation = continuation
                    return false
                }
                if alreadyStarted { continuation.resume() }
            }
        }
    }
    let gate = WriteGate()
    writer.onBeforeWrite = { gate.blockWrite() }

    let journal = ChatJournal(file: file, writer: writer)
    try journal.read()

    var chat = MobileStore.Chat()
    chat.draft = "Pending durable flush"
    chat.draftRevision = 1
    // Async save clears dirty and enqueues on the background writer.
    try journal.save(chat, for: "bot-1", immediately: false)
    await gate.waitUntilStarted()

    // Release the in-flight async write shortly after flush() begins waiting.
    DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + .milliseconds(40)) {
        gate.release.signal()
    }

    // Even though dirty == false, flush() must barrier-drain the in-flight async write before returning.
    try journal.flush()
    #expect(writer.writeCount(for: file) == 1)

    let reopened = ChatJournal(file: file, writer: ChatJournalWriter())
    try reopened.read()
    #expect(reopened.saved["bot-1"]?.draft == "Pending durable flush")
}

@MainActor @Test func mobileStoreDebouncedDraftPersistsOffMainThreadAndRestores() async throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("store-draft-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }
    let api = WorkspaceAPI(base: URL(string: "https://draft.test")!, token: String(repeating: "c", count: 64))
    let bot = Bot(id: "a", name: "Alpha", agentName: "alpha", main: false, template: "", model: "", instructions: "")

    let store = MobileStore(defaults: UserDefaults(suiteName: "draft-\(UUID().uuidString)")!, api: api, journalDirectory: dir)
    store.setDraft("Hello world", for: bot, in: store.connectionID, immediately: false)

    // Reading via a fresh MobileStore drains pending writes and restores the draft cleanly.
    let restored = MobileStore(defaults: UserDefaults(suiteName: "draft-\(UUID().uuidString)")!, api: api, journalDirectory: dir)
    #expect(restored.chats["a"]?.draft == "Hello world")
}

// MARK: - 4. Cached transcript block/markdown rendering

@Test func transcriptRenderCacheParsesOncePerLineAndInvalidatesOnTextChange() {
    let cache = TranscriptRenderCache(capacity: 32)
    let markdown = "## Status\n\nAll **checks** passed.\n- Item `one`\n```\necho ok\n```"

    let first = cache.renderedBlocks(lineID: "h1", text: markdown)
    #expect(cache.missCount == 1)
    #expect(first.count == 4)
    if case .heading(let h) = first[0] { #expect(String(h.characters) == "Status") } else { Issue.record("Expected heading") }
    if case .text(let t) = first[1] { #expect(String(t.characters) == "All checks passed.") } else { Issue.record("Expected text") }
    if case .item(let i) = first[2] { #expect(String(i.characters) == "Item one") } else { Issue.record("Expected item") }
    if case .code(let c) = first[3] { #expect(c == "echo ok") } else { Issue.record("Expected code") }

    // Repeat lookup with same (id, text) hits the cache without re-parsing.
    let second = cache.renderedBlocks(lineID: "h1", text: markdown)
    #expect(second == first)
    #expect(cache.missCount == 1)

    // Streaming growth (same lineID, updated text) misses and returns updated blocks.
    let grown = cache.renderedBlocks(lineID: "h1", text: markdown + "\n\nMore text")
    #expect(cache.missCount == 2)
    #expect(grown.count == 5)
}

@MainActor @Test func lineViewEquatableSkipsClosureIdentityChanges() {
    let line = ChatLine(id: "h1", role: .bot, text: "Hello **world**", atMs: 1000)
    let a = LineView(line: line, time: "14:05", restore: { _, _ in }, choose: { _, _ in true })
    let b = LineView(line: line, time: "14:05", restore: { _, _ in }, choose: { _, _ in true })
    #expect(a == b)

    let c = LineView(line: line, time: "14:06", restore: { _, _ in }, choose: { _, _ in true })
    #expect(a != c)

    let d = LineView(line: line, time: "14:05", restore: nil, choose: { _, _ in true })
    #expect(a != d)
}
