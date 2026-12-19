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
