import Foundation
import Testing
@testable import SwarmHub

private let receiptsBot = Bot(id: "b1", name: "Alpha", agentName: "alpha", main: false, template: "codex", model: "", instructions: "")
private let receiptsSession = SessionRef(core: "c1", address: "t1", createdMs: 1)

private func personEntries(in chat: MobileStore.Chat, signal: OutgoingReadSignal = OutgoingReadSignal()) -> [CoalescedTimelineEntry] {
    chat.displayEntries(readSignal: signal).filter { $0.line?.role == .person }
}

@MainActor @Test func receiptStatusTransitionsPendingSentDeliveredRead() throws {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)

    // 1. Pending (`.waiting` and `.sending`)
    chat.outbox = [
        MobileStore.Chat.Outgoing(id: "local-1", text: "Hello", atMs: 1_000, draftRevision: 1, delivery: .waiting)
    ]
    chat.rebuild()
    #expect(personEntries(in: chat).map(\.receipt) == [.pending])

    chat.outbox[0].delivery = .sending
    chat.rebuild()
    #expect(personEntries(in: chat).map(\.receipt) == [.pending])

    // 2. Sent (`.queued` in outbox, then journal row with `state == "pending"`)
    chat.outbox[0].delivery = .queued
    chat.outbox[0].session = receiptsSession
    chat.outbox[0].taskID = 10
    chat.rebuild()
    #expect(personEntries(in: chat).map(\.receipt) == [.sent])

    chat.upsertHistoryItem(HistoryPage.Item(id: 10, kind: "task", state: "pending", text: "Hello", atMs: 1_000))
    #expect(personEntries(in: chat).map(\.receipt) == [.sent])
    #expect(personEntries(in: chat).first?.id == "local-1")

    // 3. Delivered (journal row settles to `state == "sent"`, no reply yet)
    chat.upsertHistoryItem(HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Hello", atMs: 1_000))
    #expect(personEntries(in: chat).map(\.receipt) == [.delivered])

    // 4a. Read via live turn response (bot started streaming / tools / steps)
    #expect(personEntries(in: chat, signal: OutgoingReadSignal(botBeganResponding: true)).map(\.receipt) == [.read])

    // 4b. Read via persisted bot reply in transcript
    chat.upsertHistoryItem(HistoryPage.Item(id: 11, kind: "reply", state: "saved", text: "Hi there!", atMs: 2_000, replyToId: 10))
    #expect(personEntries(in: chat).map(\.receipt) == [.read])
}

@MainActor @Test func acceptedOutboxMapsToDeliveredAndFailedOrUncertainReturnNil() {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    chat.outbox = [
        MobileStore.Chat.Outgoing(id: "local-ok", text: "Dispatched", atMs: 1_000, draftRevision: 1, delivery: .accepted),
        MobileStore.Chat.Outgoing(id: "local-fail", text: "Failed", atMs: 2_000, draftRevision: 2, delivery: .failed("offline")),
        MobileStore.Chat.Outgoing(id: "local-unc", text: "Uncertain", atMs: 3_000, draftRevision: 3, delivery: .uncertain("timeout")),
    ]
    chat.rebuild()

    let entries = personEntries(in: chat)
    #expect(entries.count == 3, "failed and uncertain messages stay separate from healthy bubbles")
    #expect(entries.map(\.receipt) == [.delivered, nil, nil])
}

@MainActor @Test func unreadBubbleCoalescesImmediatelyAcrossLocalAndReconciledStates() throws {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)

    // First message queued on server (`.sent`)
    chat.outbox = [
        MobileStore.Chat.Outgoing(id: "local-1", text: "First line", atMs: 1_000, draftRevision: 1, delivery: .queued, session: receiptsSession, taskID: 10)
    ]
    chat.rebuild()
    #expect(personEntries(in: chat).count == 1)

    // Second message sent immediately while first is still unread (`.waiting`)
    chat.outbox.append(
        MobileStore.Chat.Outgoing(id: "local-2", text: "Second line", atMs: 2_000, draftRevision: 2, delivery: .waiting)
    )
    chat.rebuild()

    let coalescedOptimistic = personEntries(in: chat)
    #expect(coalescedOptimistic.count == 1)
    #expect(coalescedOptimistic[0].id == "local-1")
    #expect(coalescedOptimistic[0].coalescedTexts == ["First line", "Second line"])
    #expect(coalescedOptimistic[0].line?.text == "First line\nSecond line")
    #expect(coalescedOptimistic[0].receipt == .pending, "combined receipt uses least-progressed message state")

    // Reconcile first message as delivered (`state == "sent"`) and second as queued (`state == "pending"`)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "First line", atMs: 1_000),
        HistoryPage.Item(id: 11, kind: "task", state: "pending", text: "Second line", atMs: 2_000),
    ], before: nil))
    chat.outbox[0].session = receiptsSession
    chat.outbox[0].taskID = 11
    chat.rebuild()

    let coalescedMixed = personEntries(in: chat)
    #expect(coalescedMixed.count == 1)
    #expect(coalescedMixed[0].id == "local-1", "stable bubble identity survives reconciliation without flicker")
    #expect(coalescedMixed[0].coalescedTexts == ["First line", "Second line"])
    #expect(coalescedMixed[0].journalIDs == [10, 11])
    #expect(coalescedMixed[0].receipt == .sent)

    // Both settle to delivered (`state == "sent"`)
    chat.upsertHistoryItem(HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Second line", atMs: 2_000))
    let coalescedDelivered = personEntries(in: chat)
    #expect(coalescedDelivered.count == 1)
    #expect(coalescedDelivered[0].receipt == .delivered)

    // Bot replies -> coalesced burst transitions to `.read` without splitting into two bubbles
    chat.upsertHistoryItem(HistoryPage.Item(id: 12, kind: "reply", state: "saved", text: "Got both!", atMs: 3_000))
    let coalescedRead = personEntries(in: chat)
    #expect(coalescedRead.count == 1)
    #expect(coalescedRead[0].receipt == .read)
    #expect(coalescedRead[0].coalescedTexts == ["First line", "Second line"])
}

@MainActor @Test func freshBubbleStartsAfterReadByLiveResponseOrBotReply() {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)

    // Message 10 delivered and currently being answered by the bot (`activeHumanTask == 10`)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "First question", atMs: 1_000),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Follow-up after read", atMs: 2_000),
    ], before: nil))
    chat.outbox.append(
        MobileStore.Chat.Outgoing(id: "local-12", text: "And one more", atMs: 3_000, draftRevision: 1, delivery: .waiting)
    )
    chat.rebuild()

    let signal = OutgoingReadSignal(botBeganResponding: true, activeHumanTask: 10)
    let entries = personEntries(in: chat, signal: signal)
    #expect(entries.count == 2, "new message after a read bubble starts a fresh bubble; subsequent unread message coalesces into the new bubble")
    #expect(entries[0].line?.text == "First question")
    #expect(entries[0].receipt == .read)
    #expect(entries[1].coalescedTexts == ["Follow-up after read", "And one more"])
    #expect(entries[1].receipt == .pending)

    // After a persisted bot reply, a fresh user message also starts a new bubble
    var chat2 = MobileStore.Chat()
    chat2.select(receiptsSession)
    chat2.apply(HistoryPage(items: [
        HistoryPage.Item(id: 1, kind: "task", state: "sent", text: "Before reply", atMs: 1_000),
        HistoryPage.Item(id: 2, kind: "reply", state: "saved", text: "Bot answer", atMs: 2_000),
        HistoryPage.Item(id: 3, kind: "task", state: "sent", text: "After reply", atMs: 3_000),
    ], before: nil))
    let entries2 = personEntries(in: chat2)
    #expect(entries2.count == 2)
    #expect(entries2[0].line?.text == "Before reply")
    #expect(entries2[0].receipt == .read)
    #expect(entries2[1].line?.text == "After reply")
    #expect(entries2[1].receipt == .delivered)
}

@MainActor @Test func choiceAnswerAndDayBoundaryDoNotCoalesceWithPlainMessages() {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    let day1: Int64 = 1_700_000_000_000
    let day2: Int64 = day1 + 86_400_000
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 1, kind: "task", state: "sent", text: "Day one", atMs: day1),
        HistoryPage.Item(id: 2, kind: "task", state: "sent", text: "Day two", atMs: day2),
        HistoryPage.Item(id: 3, kind: "task", state: "sent", text: "In reply to “Alpha: Pick one”\nOption A", atMs: day2 + 1_000),
    ], before: nil))

    let entries = personEntries(in: chat)
    #expect(entries.count == 3)
    #expect(entries.map(\.receipt) == [.delivered, .delivered, .delivered])
}

@MainActor @Test func lineViewEquatableTracksReceiptAndCoalescedTexts() {
    let line = ChatLine(id: "h1", role: .person, text: "Hi", atMs: 1_000)
    let sent = LineView(line: line, time: "14:05", coalescedTexts: [], receiptStatus: .sent, choose: { _, _ in true })
    let delivered = LineView(line: line, time: "14:05", coalescedTexts: [], receiptStatus: .delivered, choose: { _, _ in true })
    let read = LineView(line: line, time: "14:05", coalescedTexts: [], receiptStatus: .read, choose: { _, _ in true })
    let expanded = LineView(line: line, time: "14:05", coalescedTexts: ["Hi", "More"], receiptStatus: .sent, choose: { _, _ in true })

    #expect(sent != delivered)
    #expect(delivered != read)
    #expect(sent != expanded)
    #expect(read == LineView(line: line, time: "14:05", coalescedTexts: [], receiptStatus: .read, choose: { _, _ in true }))
}

@MainActor @Test func coalescedUnreadBurstDoesNotSplitWhenBotReplyHasReplyToID() {
    // 2-message unread burst where reply carries replyToId targeting the burst and only one line has answerId
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "First part", atMs: 1_000),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Second part", atMs: 2_000, answerId: 12),
        HistoryPage.Item(id: 12, kind: "reply", state: "saved", text: "Answered both!", atMs: 3_000, replyToId: 11),
    ], before: nil))

    let entries = personEntries(in: chat)
    #expect(entries.count == 1, "unread burst answered by a single bot reply with replyToId must not split")
    #expect(entries[0].receipt == .read)
    #expect(entries[0].coalescedTexts == ["First part", "Second part"])
    #expect(entries[0].journalIDs == [10, 11])
    #expect(entries[0].line?.answerID == 12)

    // Batched reply with replyToId pointing to first line and replyToIds covering the whole burst
    var batchedChat = MobileStore.Chat()
    batchedChat.select(receiptsSession)
    batchedChat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Line A", atMs: 1_000, answerId: 12),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Line B", atMs: 2_000),
        HistoryPage.Item(id: 12, kind: "reply", state: "saved", text: "Batched answer", atMs: 3_000, replyToId: 10, replyToIds: [10, 11]),
    ], before: nil))

    let batchedEntries = personEntries(in: batchedChat)
    #expect(batchedEntries.count == 1)
    #expect(batchedEntries[0].receipt == .read)
    #expect(batchedEntries[0].coalescedTexts == ["Line A", "Line B"])
    #expect(batchedEntries[0].line?.answerID == 12)
}

@MainActor @Test func threeLineCoalescedBurstPreservesMiddleAnswerID() {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Line 1", atMs: 1_000),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Line 2", atMs: 2_000, answerId: 13),
        HistoryPage.Item(id: 12, kind: "task", state: "sent", text: "Line 3", atMs: 3_000),
        HistoryPage.Item(id: 13, kind: "reply", state: "saved", text: "Got all three", atMs: 4_000, replyToId: 12),
    ], before: nil))

    let entries = personEntries(in: chat)
    #expect(entries.count == 1)
    #expect(entries[0].receipt == .read)
    #expect(entries[0].coalescedTexts == ["Line 1", "Line 2", "Line 3"])
    #expect(entries[0].journalIDs == [10, 11, 12])
    #expect(entries[0].line?.answerID == 13, "middle line's answerID must be preserved across 3+ merged lines")
}

@MainActor @Test func botReplyTargetingEarlierMessageDoesNotMarkUnreadFollowUpReadOrMergeIt() {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Question 1", atMs: 1_000, answerId: 12),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Follow-up 2", atMs: 2_000),
        HistoryPage.Item(id: 12, kind: "reply", state: "saved", text: "Answer to Q1", atMs: 3_000, replyToId: 10),
    ], before: nil))

    let initial = personEntries(in: chat)
    #expect(initial.count == 2, "unread follow-up M2 must not merge with M1 already answered by R1")
    #expect(initial[0].line?.text == "Question 1")
    #expect(initial[0].receipt == .read)
    #expect(initial[1].line?.text == "Follow-up 2")
    #expect(initial[1].receipt == .delivered, "bot reply targeting M1 (replyToId < M2.journalID) must not mark M2 as read")

    // When the bot later starts working on M2 (`activeHumanTask == 11`), M2 becomes .read
    // but must STILL not retroactively merge into M1 (different read boundary).
    let liveOnM2 = personEntries(in: chat, signal: OutgoingReadSignal(botBeganResponding: false, activeHumanTask: 11))
    #expect(liveOnM2.count == 2)
    #expect(liveOnM2.map(\.receipt) == [.read, .read])

    // When the bot later posts R2 targeting M2, M1 and M2 stay separate bubbles.
    chat.upsertHistoryItem(HistoryPage.Item(id: 13, kind: "reply", state: "saved", text: "Answer to Q2", atMs: 4_000, replyToId: 11))
    let afterR2 = personEntries(in: chat)
    #expect(afterR2.count == 2)
    #expect(afterR2.map(\.receipt) == [.read, .read])

    // Untargeted bot reply (replyToId == nil) marks earlier-journalID tasks read, not higher-journalID tasks.
    var untargetedChat = MobileStore.Chat()
    untargetedChat.select(receiptsSession)
    untargetedChat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Earlier", atMs: 1_000),
        HistoryPage.Item(id: 15, kind: "task", state: "sent", text: "Higher ID", atMs: 1_500),
        HistoryPage.Item(id: 12, kind: "reply", state: "saved", text: "Untargeted", atMs: 2_000),
    ], before: nil))
    let untargetedEntries = personEntries(in: untargetedChat)
    #expect(untargetedEntries.count == 2)
    #expect(untargetedEntries[0].receipt == .read)
    #expect(untargetedEntries[1].receipt == .delivered)
}

@MainActor @Test func activeHumanTaskMarksReadWithoutBotBeganRespondingAndProtectsLocalOutbox() {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Active task", atMs: 1_000),
        HistoryPage.Item(id: 11, kind: "task", state: "sent", text: "Queued next", atMs: 2_000),
    ], before: nil))

    // Even when botBeganResponding flickers false (thinking / between tool calls),
    // activeHumanTask == 10 keeps task 10 as .read without regressing to .delivered.
    let thinkingSignal = OutgoingReadSignal(botBeganResponding: false, activeHumanTask: 10)
    let entries = personEntries(in: chat, signal: thinkingSignal)
    #expect(entries.count == 2)
    #expect(entries[0].line?.text == "Active task")
    #expect(entries[0].receipt == .read)
    #expect(entries[1].line?.text == "Queued next")
    #expect(entries[1].receipt == .delivered)

    // Brand-new local outbox message with journalID == nil must NOT be marked .read just because
    // botBeganResponding is true (whether activeHumanTask is nil or unmatched).
    var localChat = MobileStore.Chat()
    localChat.select(receiptsSession)
    localChat.outbox = [
        MobileStore.Chat.Outgoing(id: "local-accepted", text: "Brand new", atMs: 1_000, draftRevision: 1, delivery: .accepted)
    ]
    localChat.rebuild()
    #expect(personEntries(in: localChat, signal: OutgoingReadSignal(botBeganResponding: true, activeHumanTask: nil)).map(\.receipt) == [.delivered])
    #expect(personEntries(in: localChat, signal: OutgoingReadSignal(botBeganResponding: true, activeHumanTask: 99)).map(\.receipt) == [.delivered])
}

private final class ReceiptSessionURLProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: (URLRequest) -> (Int, String)] = [:]

    static func register(host: String, handler: @escaping (URLRequest) -> (Int, String)) {
        lock.withLock { handlers[host] = handler }
    }

    static func unregister(host: String) {
        lock.withLock { handlers.removeValue(forKey: host) }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let host = request.url?.host ?? ""
        let handler = Self.lock.withLock { Self.handlers[host] }
        let (status, body) = handler?(request) ?? (404, "{}")
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": "application/json"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

@MainActor @Test func outgoingReadSignalIsScopedToAuthoritativeSession() async throws {
    let host = "receipt-session-\(UUID().uuidString.lowercased()).test"
    let workspaceS1JSON = #"{"core":"c1","agents":[{"address":"t1","name":"alpha","state":"live","created_ms":1,"active_human_task":10}],"templates":[]}"#
    let historyS1JSON = #"{"items":[{"id":10,"kind":"task","state":"sent","text":"Hello S1","at_ms":1000}],"before":10}"#
    ReceiptSessionURLProtocol.register(host: host) { request in
        switch request.url?.path {
        case "/api/workspace":
            return (200, workspaceS1JSON)
        case "/api/history/c1/t1/1":
            return (200, historyS1JSON)
        default:
            return (200, #"{"items":[],"more":false}"#)
        }
    }
    defer { ReceiptSessionURLProtocol.unregister(host: host) }

    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [ReceiptSessionURLProtocol.self]
    var api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: String(repeating: "a", count: 64))
    api.session = URLSession(configuration: config)
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let store = MobileStore(defaults: UserDefaults(suiteName: host)!, api: api, journalDirectory: directory)
    let conn = store.connectionID

    // Activate workspace S1 (live agent on S1 with activeHumanTask == 10) and load session S1.
    let workspaceS1 = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(workspaceS1JSON.utf8))
    store.activate(api, workspace: workspaceS1)
    await store.loadChat(receiptsBot, in: conn)
    #expect(store.chats[receiptsBot.id]?.session == receiptsSession)
    let matchingSignal = store.outgoingReadSignal(for: receiptsBot, in: conn)
    #expect(matchingSignal.activeHumanTask == 10)

    // Now workspace advances to a newer live session S2 while displayed chat still shows S1.
    let workspaceS2 = try WorkspaceAPI.decoder.decode(
        Workspace.self,
        from: Data(#"{"core":"c1","agents":[{"address":"t2","name":"alpha","state":"live","created_ms":2,"active_human_task":42}],"templates":[]}"#.utf8)
    )
    store.activate(api, workspace: workspaceS2)
    #expect(store.chats[receiptsBot.id]?.session == receiptsSession, "displayed chat is still showing older session S1")
    let staleSessionSignal = store.outgoingReadSignal(for: receiptsBot, in: conn)
    #expect(staleSessionSignal == OutgoingReadSignal(), "live read signal from S2 must never apply to displayed older session S1")
}

@MainActor @Test func coalescedBubblePreservesAndDeduplicatesBothAttachmentsAndAttachmentNames() throws {
    var chat = MobileStore.Chat()
    chat.select(receiptsSession)
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(
            id: 10,
            kind: "task",
            state: "sent",
            text: "First with server files",
            atMs: 1_000,
            files: [
                HistoryTaskFile(id: 1, name: "server-only.png", bytes: 128),
                HistoryTaskFile(id: 2, name: "shared.jpg", bytes: 256),
            ]
        )
    ], before: nil))
    let localShared = TaskAttachment(name: "shared.jpg", mime: "image/jpeg", data: Data([0xFF, 0xD8]))
    let localNew = TaskAttachment(name: "local-only.jpg", mime: "image/jpeg", data: Data([0xFF, 0xD8]))
    chat.outbox = [
        MobileStore.Chat.Outgoing(
            id: "local-2",
            text: "Second with local photos",
            attachments: [localShared, localNew],
            atMs: 2_000,
            draftRevision: 1,
            delivery: .waiting
        )
    ]
    chat.rebuild()

    let entries = personEntries(in: chat)
    #expect(entries.count == 1)
    let mergedLine = try #require(entries[0].line)
    #expect(mergedLine.attachments.map(\.name) == ["shared.jpg", "local-only.jpg"])
    #expect(mergedLine.attachmentNames == ["server-only.png", "shared.jpg"])
    #expect(
        LineView.visibleAttachmentNames(for: mergedLine) == ["server-only.png"],
        "coalesced bubbles render both local attachments and non-duplicate server attachmentNames"
    )
}

@MainActor @Test func attachmentPendingOpacityFallsBackToLinePendingWhenReceiptStatusIsNil() {
    let pendingLine = ChatLine(id: "p1", role: .person, text: "Photo", atMs: 1_000, pending: true)
    let settledLine = ChatLine(id: "p2", role: .person, text: "Photo", atMs: 1_000, pending: false)

    // Nil receiptStatus falls back to line.pending (matching bubbleOpacity)
    #expect(LineView.isVisuallyPending(line: pendingLine, receiptStatus: nil) == true)
    #expect(LineView.attachmentThumbnailOpacity(line: pendingLine, receiptStatus: nil) == 0.72)
    #expect(LineView.attachmentChipOpacity(line: pendingLine, receiptStatus: nil) == 0.55)

    #expect(LineView.isVisuallyPending(line: settledLine, receiptStatus: nil) == false)
    #expect(LineView.attachmentThumbnailOpacity(line: settledLine, receiptStatus: nil) == 1.0)
    #expect(LineView.attachmentChipOpacity(line: settledLine, receiptStatus: nil) == 0.78)

    // Explicit receiptStatus takes precedence over line.pending
    #expect(LineView.isVisuallyPending(line: settledLine, receiptStatus: .pending) == true)
    #expect(LineView.attachmentThumbnailOpacity(line: settledLine, receiptStatus: .pending) == 0.72)
    #expect(LineView.attachmentChipOpacity(line: settledLine, receiptStatus: .pending) == 0.55)

    #expect(LineView.isVisuallyPending(line: pendingLine, receiptStatus: .sent) == false)
    #expect(LineView.attachmentThumbnailOpacity(line: pendingLine, receiptStatus: .sent) == 1.0)
    #expect(LineView.attachmentChipOpacity(line: pendingLine, receiptStatus: .sent) == 0.78)
}

@MainActor @Test func lineViewEquatableTracksInlineCancelQueued() {
    let line = ChatLine(id: "q1", role: .person, text: "First\nSecond", atMs: 1_000, pending: false)
    let withoutCancel = LineView(line: line, time: "14:05", cancelQueuedID: nil, cancelQueued: nil,
                                 coalescedTexts: ["First", "Second"], receiptStatus: .sent, choose: { _, _ in true })
    let withoutHandler = LineView(line: line, time: "14:05", cancelQueuedID: "local-1", cancelQueued: nil,
                                  coalescedTexts: ["First", "Second"], receiptStatus: .sent, choose: { _, _ in true })
    let withCancelFirst = LineView(line: line, time: "14:05", cancelQueuedID: "local-1", cancelQueued: { _ in },
                                   coalescedTexts: ["First", "Second"], receiptStatus: .sent, choose: { _, _ in true })
    let withCancelFirstDuplicate = LineView(line: line, time: "14:05", cancelQueuedID: "local-1", cancelQueued: { _ in },
                                            coalescedTexts: ["First", "Second"], receiptStatus: .sent, choose: { _, _ in true })
    let withCancelSecond = LineView(line: line, time: "14:05", cancelQueuedID: "local-2", cancelQueued: { _ in },
                                    coalescedTexts: ["First", "Second"], receiptStatus: .sent, choose: { _, _ in true })

    #expect(withoutCancel == withoutHandler)
    #expect(withoutCancel != withCancelFirst)
    #expect(withCancelFirst == withCancelFirstDuplicate)
    #expect(withCancelFirst != withCancelSecond,
            "coalesced entry must re-render when the cancellable queued outbox item ID changes")
}
