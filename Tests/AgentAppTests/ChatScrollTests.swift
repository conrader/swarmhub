import AppKit
import Foundation
import Testing
import SwiftUI
@testable import AgentApp

// P50: chats always open at their newest message, with explicit jumps and Jump to latest. The view-model only: no real scrolling, no sleeps.

@MainActor private func store(at url: URL) -> AppStore {
    AppStore(storeURL: url, autoStart: false, backendFactory: { _ in MockBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
}

@MainActor @Test func openingAlwaysLandsAtTheNewestEvenWithSavedPositions() throws {
    let url = temporaryStore(), first = store(at: url)
    let bot = Bot(name: "Alpha", backend: .herdr), group = GroupChat(name: "Team", memberIDs: [bot.id])
    let chat = (0..<6).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "line \($0)") }
    bot.messages = chat; group.messages = Array(chat.prefix(4).map { ChatMessage(role: $0.role, content: $0.content) })
    first.bots = [bot]; first.groups = [group]
    first.chatScroll.saw(bot.id, top: chat[2].id, atBottom: false)
    first.chatScroll.saw(group.id, top: group.messages[1].id, atBottom: false)
    first.chatScroll.saw(group.id, top: group.messages[1].id, atBottom: true)
    first.save()

    let second = store(at: url)
    #expect(second.chatScroll.positions == [bot.id: chat[2].id])
    #expect(second.chatScroll.open(bot.id, shown: second.bots[0].messages.map(\.id)) == .newest, "reopening always lands at the newest")
    #expect(second.chatScroll.positions[bot.id] == nil && second.chatScroll.jumpLabel(bot.id) == nil)
    #expect(second.chatScroll.open(group.id, shown: group.messages.map(\.id)) == .newest)
}

@MainActor @Test func anOldStoreWithoutPositionsLoads() throws {
    let url = temporaryStore()
    try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let bot = Bot(name: "Alpha", backend: .herdr); bot.messages = [ChatMessage(role: .user, content: "hi")]
    var json = try #require(JSONSerialization.jsonObject(with: JSONEncoder().encode(StoreFile(bots: [bot], groups: []))) as? [String: Any])
    #expect(json["scrollPositions"] == nil, "absent while empty")
    json["scrollPositions"] = nil
    try JSONSerialization.data(withJSONObject: json).write(to: url)
    let loaded = store(at: url)
    #expect(loaded.bots.map(\.name) == ["Alpha"] && loaded.chatScroll.positions.isEmpty)
    #expect(loaded.chatScroll.open(bot.id, shown: bot.messages.map(\.id)) == .newest)
}

@MainActor @Test func aGoneMessageFallsBackToTheNewest() {
    let model = ChatScrollModel(), chat = UUID(), kept = UUID(), gone = UUID()
    model.saw(chat, top: gone, atBottom: false)
    #expect(model.open(chat, shown: [kept]) == .newest, "deleted, hidden as [SILENT] or trimmed")
    model.opened(chat, top: nil, atBottom: true)
    #expect(model.positions[chat] == nil && model.jumpLabel(chat) == nil)
}

@MainActor @Test func newCountsOnlyMessagesThatArriveWhileScrolledUp() {
    let model = ChatScrollModel(), chat = UUID(), other = UUID(), row = UUID()
    #expect(model.arrived(chat, count: 2), "at the bottom: follow, nothing counted")
    #expect(model.jumpLabel(chat) == nil && model.follows(chat))
    model.saw(chat, top: row, atBottom: false)
    #expect(model.jumpLabel(chat) == "Jump to latest" && !model.follows(chat))
    #expect(!model.arrived(chat, count: 2)); #expect(!model.arrived(chat, count: 1))
    #expect(model.jumpLabel(chat) == "Jump to latest · 3 new" && model.jumpLabel(other) == nil, "per conversation")
    // Opening resets to the newest; while the opening scroll settles, what the view shows is not the user's position.
    #expect(model.open(chat, shown: [row]) == .newest)
    #expect(model.jumpLabel(chat) == nil)
    model.saw(chat, top: row, atBottom: false)
    #expect(model.jumpLabel(chat) == nil, "ignored while opening")
    model.opened(chat, top: nil, atBottom: true)
    model.saw(chat, top: row, atBottom: false)
    #expect(model.jumpLabel(chat) == "Jump to latest", "a new scroll-up starts at zero")
    model.saw(chat, top: row, atBottom: true)
    #expect(model.jumpLabel(chat) == nil, "scrolling back down clears the count")
}

@MainActor @Test func sendingAndJumpToLatestGoToTheBottom() {
    let model = ChatScrollModel(), chat = UUID(), row = UUID()
    model.saw(chat, top: row, atBottom: false); model.arrived(chat, count: 4)
    model.toBottom(chat)
    #expect(model.jumpLabel(chat) == nil && model.positions[chat] == nil && model.arrived(chat, count: 1), "the sent message is followed")
    #expect(model.open(chat, shown: [row]) == .newest)
}

@MainActor @Test func longChatsOpenAtTheNewestPageAndSupportExplicitJumps() {
    let model = ChatScrollModel(), viewport = ChatViewport(), chat = UUID()
    let rows = (0..<486).map { _ in UUID() }
    model.saw(chat, top: rows[242], atBottom: false)
    viewport.show(chat, order: rows, model: model)
    #expect(viewport.destination == .latest && viewport.range.last == 485 && !viewport.hasLater && viewport.hasEarlier)
    #expect(viewport.range.count <= ChatViewport.pageSize)
    viewport.jump(to: rows[242])
    #expect(viewport.range.contains(242) && viewport.hasLater && viewport.hasEarlier)
    viewport.latest()
    #expect(viewport.range.last == 485 && !viewport.hasLater && viewport.hasEarlier)
    let first = viewport.range.lowerBound
    viewport.earlier()
    #expect(viewport.range.lowerBound == first - ChatViewport.loadBatch && viewport.range.contains(first) && !viewport.hasLater)
    viewport.jump(to: rows[242])
    let upperBeforeLater = viewport.range.upperBound
    viewport.later()
    #expect(viewport.range.upperBound == upperBeforeLater + ChatViewport.loadBatch && viewport.range.contains(242))
    viewport.jump(to: rows[2])
    #expect(viewport.range.contains(2) && !viewport.hasEarlier)
    model.saw(chat, top: nil, atBottom: false)
    #expect(model.positions[chat] == nil && model.follows(chat))
}

@MainActor @Test func importedScrollPositionsSurviveSavingAndYieldToLiveRows() {
    let store = ChatScrollModel()
    let bot = UUID(), group = UUID(), row = UUID()
    store.saw(bot, top: row, atBottom: false)
    store.readingArchive(group, key: "seq:12")
    let reopened = ChatScrollModel()
    reopened.restore(store.stored)
    #expect(reopened.positions[bot] == row)
    #expect(reopened.archivePositions[group] == "seq:12")
    reopened.saw(group, top: row, atBottom: false)
    #expect(reopened.archivePositions[group] == nil && reopened.positions[group] == row)
    reopened.readingArchive(group, key: "seq:12")
    reopened.toBottom(group)
    #expect(reopened.stored?[group.uuidString] == nil)
}

@Test func growingReplyAndShrinkingViewportAreDifferentFromScrollingUp() {
    let original = ChatVisibleRows(start: -400, bottom: 600, height: 600)
    #expect(ChatVisibleRows(start: -400, bottom: 632, height: 600).tailMovedOutOfView(since: original))
    #expect(ChatVisibleRows(start: -400, bottom: 600, height: 550).tailMovedOutOfView(since: original))
    #expect(!ChatVisibleRows(start: -368, bottom: 632, height: 600).tailMovedOutOfView(since: original))
}

@MainActor @Test func openingASampleWorkflowKeepsEarlierMessagesReachable() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.loadSamples()
    store.showSampleStory(.team)
    let bot = try #require(store.selectedBot)
    let request = try #require(store.scrollTarget)
    let initial = bot.messages.map(\.id)
    let viewport = ChatViewport()
    viewport.show(bot.id, order: initial, model: store.chatScroll)
    await viewport.reveal(request, in: store)
    #expect(viewport.range == (initial.count - 2)..<initial.count)
    store.advanceSampleStory(in: bot, from: try #require(bot.sampleWalkthrough))
    viewport.show(bot.id, order: bot.messages.map(\.id), model: store.chatScroll)
    viewport.arrived(1)
    #expect(viewport.range.lowerBound == initial.count - 2)
    viewport.earlier()
    #expect(viewport.range.contains(0))
    store.showSampleStory(.team)
    #expect(bot.sampleWalkthrough?.step == .opening && bot.messages.prefix(initial.count).map(\.id) == initial)
    viewport.show(bot.id, order: bot.messages.map(\.id), model: store.chatScroll)
    await viewport.reveal(store.scrollTarget, in: store)
    #expect(viewport.range.count == 2)
    viewport.jump(to: initial[0])
    #expect(viewport.range.contains(0))
    let count = bot.messages.count
    store.showSampleStory(.team)
    #expect(bot.messages.count == count)
}

@MainActor @Test func theOpeningPageHoldsTheTailRowsThatFillTheViewByTheirText() {
    let short = (0..<200).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "line \($0)") }
    let ids = short.map(\.id)
    let store = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    store.viewportHeight = 600
    store.restore([chat.uuidString: ids[37].uuidString])
    viewport.show(chat, order: ids, model: store, rows: short)
    // Always opens at the newest page, ignoring stale saved positions. Short rows: a whole tail page (120 rows).
    #expect(viewport.range == (200 - ChatViewport.pageSize)..<200 && !viewport.hasLater)
    #expect(viewport.destination == .latest)

    // Long replies: still mounts at least `minOpeningRows` (60) and at most `pageSize` (120) so scrolling is smooth immediately.
    let long = (0..<200).map { ChatMessage(role: .assistant, content: String(repeating: "A paragraph of a long reply.\n", count: 40) + "\($0)") }
    let newest = ChatViewport(), other = UUID()
    newest.show(other, order: long.map(\.id), model: store, rows: long)
    #expect(newest.range.upperBound == 200 && newest.range.count >= ChatViewport.minOpeningRows && newest.range.count <= ChatViewport.pageSize && !newest.hasLater, "\(newest.range)")

    // Rows shorter than estimated: if the measured opening page still fails to fill the viewport, it grows upwards while pinned to the end.
    let few = (0..<200).map { ChatMessage(role: .assistant, content: String(repeating: "x\n", count: 30) + "\($0)") }
    let grows = ChatViewport(), fourth = UUID()
    grows.show(fourth, order: few.map(\.id), model: store, rows: few)
    let opened = grows.range
    #expect(opened.upperBound == 200 && opened.count >= ChatViewport.minOpeningRows && opened.count < ChatViewport.pageSize)
    let frames = Dictionary(uniqueKeysWithValues: grows.range.map { (few[$0].id, CGRect(x: 0, y: CGFloat($0 - opened.lowerBound) * 8, width: 400, height: 8)) })
    grows.measured(ChatVisibleRows(rows: frames, start: 0, bottom: CGFloat(opened.count) * 8, height: 600))
    #expect(grows.range.upperBound == 200 && grows.range.count > opened.count && !grows.hasLater)
}

@MainActor @Test func openingABotWithUnreadRepliesOrSavedPositionAlwaysLandsAtBottom() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    var rows: [ChatMessage] = []
    for n in 0..<10_000 { rows.append(ChatMessage(role: n.isMultiple(of: 2) ? .user : .assistant, content: "row \(n)")) }
    rows.append(ChatMessage(role: .assistant, content: "[SILENT]"))
    let bot = Bot(name: "Long", backend: .mock, messages: rows), other = Bot(name: "Other", backend: .mock)
    store.bots = [other, bot]
    store.open(other, remember: false)
    store.chatScroll.saw(bot.id, top: rows[100].id, atBottom: false)
    bot.unreadCount = 2_500
    store.open(bot, remember: false)
    #expect(bot.unreadCount == 0)
    #expect(store.chatScroll.positions[bot.id] == nil && store.chatScroll.jumpLabel(bot.id) == nil)
    let order = rows.filter { !$0.isSilent }.map(\.id)
    let viewport = ChatViewport()
    viewport.show(bot.id, order: order, model: store.chatScroll)
    #expect(viewport.destination == .latest && !viewport.hasLater)
    #expect(viewport.range.last == order.count - 1 && viewport.range.count <= ChatViewport.pageSize)

    // Scrolling up, switching away, and reopening lands cleanly at the bottom again.
    store.chatScroll.saw(bot.id, top: rows[100].id, atBottom: false)
    store.open(other, remember: false)
    store.open(bot, remember: false)
    let again = ChatViewport()
    again.show(bot.id, order: order, model: store.chatScroll)
    #expect(again.destination == .latest && !again.hasLater && again.range.last == order.count - 1)
    #expect(store.chatScroll.positions[bot.id] == nil && store.chatScroll.jumpLabel(bot.id) == nil)
}

@MainActor @Test func earliestUnreadCountsOnlyShownReplies() {
    let bot = Bot(name: "B", backend: .mock, messages: [
        ChatMessage(role: .assistant, content: "a"), ChatMessage(role: .user, content: "q"),
        ChatMessage(role: .assistant, content: "b"), ChatMessage(role: .assistant, content: "NO_REPLY"),
        ChatMessage(role: .system, content: "note"), ChatMessage(role: .assistant, content: "c"),
    ])
    #expect(bot.earliestUnread(0) == nil)
    #expect(bot.earliestUnread(1)?.id == bot.messages[5].id)
    #expect(bot.earliestUnread(2)?.id == bot.messages[2].id)
    #expect(bot.earliestUnread(9)?.id == bot.messages[0].id, "more unread than replies: the first reply")
}

@Test func transcriptProjectionsRefreshWhenMessageTextChanges() {
    let user = ChatMessage(role: .user, content: "**One**")
    #expect(user.userText.string == "One")
    user.content = "**Two**"
    #expect(user.userText.string == "Two")
    let reply = ChatMessage(role: .assistant, content: "https://example.org/a")
    #expect(reply.replyLayout.text.parts.first?.first?.links?.bare == ["https://example.org/a"])
    reply.content = "Other words"
    #expect(reply.replyLayout.text.parts.first?.first?.links?.all == [])
}

@MainActor @Test func theEarliestUnreadSkipsRowsTheUnreadCountDoesNotCount() {
    let first = ChatMessage(role: .assistant, content: "first unread", turnState: .finished)
    let second = ChatMessage(role: .assistant, content: "second unread", turnState: .finished)
    let bot = Bot(name: "B", backend: .mock, messages: [
        ChatMessage(role: .assistant, content: "read before", turnState: .finished), first,
        ChatMessage(role: .assistant, content: "Stopped half", turnState: .stopped), second,
        ChatMessage(role: .assistant, content: "", isStreaming: true),
    ])
    #expect(bot.earliestUnread(2)?.id == first.id, "the streaming placeholder and the stopped reply are not unread replies")
}

@MainActor @Test func openingFromTheAttentionViewOpensTheSelectedChatAtTheBottom() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let reply = ChatMessage(role: .assistant, content: "new")
    let bot = Bot(name: "B", backend: .mock, messages: [ChatMessage(role: .user, content: "q"), reply, ChatMessage(role: .assistant, content: "newer")])
    let group = GroupChat(name: "G", memberIDs: [bot.id])
    group.messages = [ChatMessage(role: .assistant, content: "g1"), ChatMessage(role: .assistant, content: "g2")]
    store.bots = [bot]; store.groups = [group]
    store.open(bot, remember: false)
    store.chatScroll.saw(bot.id, top: bot.messages[0].id, atBottom: false)
    store.showOnlyAttention = true
    bot.unreadCount = 2
    store.open(bot, remember: false)
    #expect(store.chatScroll.takeUnreadOpening(bot.id) == nil)
    #expect(store.chatScroll.positions[bot.id] == nil && store.chatScroll.jumpLabel(bot.id) == nil)
    store.open(group, remember: false)
    store.chatScroll.saw(group.id, top: group.messages[0].id, atBottom: false)
    store.showOnlyAttention = true
    group.unreadCount = 2
    store.open(group, remember: false)
    #expect(store.chatScroll.takeUnreadOpening(group.id) == nil)
    #expect(store.chatScroll.positions[group.id] == nil && store.chatScroll.jumpLabel(group.id) == nil)
}

@MainActor @Test func staleUnreadOpeningStillOpensAtTheBottom() {
    let rows = (0..<10).map { ChatMessage(role: .assistant, content: "row \($0)", createdAt: Date(timeIntervalSince1970: Double($0) * 10)) }
    let hidden = ChatMessage(role: .assistant, content: "gone", createdAt: Date(timeIntervalSince1970: 55))
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    model.opensUnread(chat, at: .init(hidden))
    viewport.show(chat, order: rows.map(\.id), model: model, rows: rows)
    #expect(viewport.destination == .latest && !viewport.hasLater)
    #expect(model.takeUnreadOpening(chat) == nil)
}

// A chat at its newest stays there: only the person scrolling up takes it away from the bottom.
@Test func aChatAtItsNewestStaysPinnedWhenItsOwnLayoutMovesTheBottomOutOfView() {
    var pin = ChatPin()
    // Rows measured late, a swapped bubble or a page laid out after the scroll: the view goes back to the bottom.
    #expect(pin.observed(atBottom: false, following: true, holds: false, hasLater: false) == .scrollToBottom)
    #expect(pin.observed(atBottom: false, following: true, holds: false, hasLater: true) == .newestPage)
    // A text selection holds the view: nothing moves, and the chat is not counted as scrolled up.
    #expect(pin.observed(atBottom: false, following: true, holds: true, hasLater: false) == .hold)
    #expect(pin.observed(atBottom: true, following: true, holds: false, hasLater: false) == .record)
}

@Test func onlyThePersonScrollingUpLeavesTheBottom() {
    var pin = ChatPin()
    pin.scrolled(delta: -3)
    #expect(pin.observed(atBottom: false, following: true, holds: false, hasLater: false) == .scrollToBottom, "scrolling down is not reading older messages")
    pin.scrolled(delta: 4)
    #expect(pin.observed(atBottom: false, following: true, holds: false, hasLater: false) == .record, "the person reads older messages: the position is theirs")
    // Back at the bottom by hand: pinned again, and later layout keeps it there.
    #expect(pin.observed(atBottom: true, following: true, holds: false, hasLater: false) == .record)
    #expect(pin.observed(atBottom: false, following: true, holds: false, hasLater: false) == .scrollToBottom)
    // Sending or Jump to latest pins it too.
    pin.scrolled(delta: 4); pin.pinned()
    #expect(pin.observed(atBottom: false, following: true, holds: false, hasLater: false) == .scrollToBottom)
}

@Test func aChatAwayFromItsNewestKeepsWhereThePersonIs() {
    var pin = ChatPin()
    // Opened at a saved or unread row, a found message or an earlier page: not following, the position is recorded.
    #expect(pin.observed(atBottom: false, following: false, holds: false, hasLater: true) == .record)
    #expect(pin.observed(atBottom: false, following: false, holds: false, hasLater: false) == .record)
}

// The viewport with a recording scroller: what the transcript does as its rows are measured.
@MainActor private final class RecordingScroller: ChatScrolling {
    var toBottom = 0
    var rowScrolls: [(UUID, UnitPoint?)] = []
    func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) {
        if (id as? String) == ChatScrollAnchor.bottom { toBottom += 1 }
        else if let row = id as? UUID { rowScrolls.append((row, anchor)) }
    }
}

@MainActor private final class RecordingScrollAdjuster: ChatScrollOffsetAdjusting {
    var deltas: [CGFloat] = []
    @discardableResult
    func adjustVerticalScroll(by deltaY: CGFloat) -> CGFloat {
        deltas.append(deltaY)
        return deltaY
    }
}

@MainActor private func settledAtTheNewest(_ count: Int = 40) async -> (ChatViewport, ChatScrollModel, RecordingScroller, UUID, [UUID]) {
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport(), scroller = RecordingScroller()
    let ids = (0..<count).map { _ in UUID() }
    viewport.show(chat, order: ids, model: model)
    viewport.attach(scroller)
    await viewport.position(proxy: scroller)
    let sampleIndex = max(0, count - 10)
    viewport.measured(ChatVisibleRows(rows: [ids[sampleIndex]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -1000, bottom: 600, height: 600))
    return (viewport, model, scroller, chat, ids)
}

@MainActor @Test func afterSendingTheChatStaysAtTheBottomAsTheBubbleChanges() async {
    let (viewport, model, scroller, chat, initial) = await settledAtTheNewest()
    var ids = initial
    viewport.personScrolled(delta: 4)
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -700, bottom: 900, height: 600))
    #expect(model.jumpLabel(chat) == "Jump to latest", "the person scrolled up to read")
    // Sending returns to the newest from wherever the person was.
    viewport.latest()
    ids.append(UUID())
    viewport.show(chat, order: ids, model: model)
    viewport.arrived(1)
    await viewport.position(proxy: scroller)
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -1000, bottom: 600, height: 600))
    #expect(model.jumpLabel(chat) == nil)
    // The bubble is swapped or a row above is laid out again: the bottom leaves the view with no scroll by the person.
    let before = scroller.toBottom
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -900, bottom: 700, height: 600))
    #expect(scroller.toBottom == before + 1 && model.jumpLabel(chat) == nil && model.follows(chat))
}

@MainActor @Test func scrollingUpWhileTheReplyGrowsLeavesTheViewWithThePerson() async {
    let (viewport, model, scroller, chat, ids) = await settledAtTheNewest()
    let revision = viewport.revision, scrolls = scroller.toBottom
    // A token lands as the person starts to scroll up, before the view reports the move.
    viewport.personScrolled(delta: 3)
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -1000, bottom: 640, height: 600))
    viewport.grew(proxy: scroller)
    #expect(viewport.revision == revision && scroller.toBottom == scrolls, "nothing pulls the view back down")
    #expect(model.jumpLabel(chat) == "Jump to latest")
    viewport.show(chat, order: ids + [UUID()], model: model)
    viewport.arrived(1)
    #expect(viewport.revision == revision && model.jumpLabel(chat) == "Jump to latest · 1 new")
}

@MainActor @Test func backAtTheBottomByHandAfterAFoundMessageTheChatFollowsAgain() async {
    let (viewport, model, scroller, chat, ids) = await settledAtTheNewest()
    viewport.jump(to: ids[36])
    #expect(!viewport.hasLater)
    viewport.measured(ChatVisibleRows(rows: [ids[36]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -700, bottom: 900, height: 600))
    await viewport.position(proxy: scroller)
    #expect(model.jumpLabel(chat) == "Jump to latest")
    // The person scrolls down to the newest by hand; then the reply grows.
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -1000, bottom: 600, height: 600))
    #expect(model.jumpLabel(chat) == nil && viewport.destination == .latest)
    let before = scroller.toBottom
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -900, bottom: 700, height: 600))
    #expect(scroller.toBottom == before + 1 && model.follows(chat))
}

// Sending from anywhere in the chat (a choice card, Retry, steering) returns it to the newest, as the composer does.
@MainActor private func scrolledUpToRead(_ viewport: ChatViewport, _ ids: [UUID]) {
    viewport.personScrolled(delta: 4)
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -700, bottom: 900, height: 600))
}

@MainActor @Test func aCardAnsweredWhileScrolledUpReturnsTheChatToTheBottom() async {
    let (viewport, model, scroller, chat, initial) = await settledAtTheNewest()
    scrolledUpToRead(viewport, initial)
    #expect(model.jumpLabel(chat) == "Jump to latest")
    // The card's answer and the bot's reply row arrive; a text selection may still hold the view.
    model.personSent(chat)
    let ids = initial + [UUID(), UUID()]
    viewport.show(chat, order: ids, model: model)
    viewport.arrived(2, follow: false)
    #expect(viewport.destination == .latest && !viewport.hasLater && viewport.range.last == ids.count - 1)
    #expect(model.jumpLabel(chat) == nil && model.follows(chat), "pinned and following, not \"2 new\"")
    await viewport.position(proxy: scroller)
    // The answered card collapses above the bottom: the newest stays in view.
    let before = scroller.toBottom
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -760, bottom: 840, height: 600))
    #expect(scroller.toBottom == before + 1 && model.follows(chat))
}

@MainActor @Test func aSendThatAddsNoRowStillReturnsTheChatToTheBottom() async {
    // Retry fills the row it retries; an approval or steer changes rows in place: only the layout changes.
    let (viewport, model, _, chat, ids) = await settledAtTheNewest(200)
    viewport.jump(to: ids[2])
    #expect(viewport.hasLater)
    let revision = viewport.revision
    model.personSent(chat)
    viewport.measured(ChatVisibleRows(rows: [ids[2]: CGRect(x: 0, y: 100, width: 400, height: 40)], start: -50, bottom: 1400, height: 600))
    #expect(viewport.revision > revision && viewport.destination == .latest && !viewport.hasLater)
    #expect(model.follows(chat) && model.jumpLabel(chat) == nil)
    // Taken once: the next measure is the person's again.
    viewport.personScrolled(delta: 4)
    let after = viewport.revision
    viewport.measured(ChatVisibleRows(rows: [ids[190]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -1500, bottom: 900, height: 600))
    #expect(viewport.revision == after)
}

@MainActor @Test func aRowShrinkingAboveAPinnedChatKeepsTheNewestInView() async {
    let (viewport, model, scroller, chat, ids) = await settledAtTheNewest()
    // A card collapses above the viewport and the view keeps the rows' offset: the newest moves; nobody scrolled.
    let before = scroller.toBottom, revision = viewport.revision
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: -60, width: 400, height: 80)], start: -1160, bottom: 440, height: 600))
    #expect(model.follows(chat) && model.jumpLabel(chat) == nil, "a shrinking row is not the person leaving the bottom")
    // Or the view keeps the top rows' place and the newest falls below the edge.
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -840, bottom: 760, height: 600))
    #expect(scroller.toBottom > before || viewport.revision > revision)
    #expect(model.follows(chat) && model.jumpLabel(chat) == nil)
}

@MainActor @Test func aSentMarkForAnotherChatIsDroppedWhenThatChatOpens() {
    let model = ChatScrollModel(), chat = UUID(), row = UUID()
    model.personSent(chat)
    #expect(model.returnsToNewest(chat))
    _ = model.open(chat, shown: [row])
    #expect(!model.returnsToNewest(chat), "the chat opens at its newest anyway")
}

@MainActor @Test func pendingSendTakesPrecedenceOverUnreadOpeningWhenOpeningChat() {
    let rows = (0..<10).map { ChatMessage(role: .assistant, content: "row \($0)", createdAt: Date(timeIntervalSince1970: Double($0) * 10)) }
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    // Answering an approval from Needs Attention marks a send, then opening the chat records an unread anchor.
    model.personSent(chat)
    model.opensUnread(chat, at: .init(rows[2]))
    viewport.show(chat, order: rows.map(\.id), model: model, rows: rows)
    #expect(viewport.destination == .latest)
    #expect(model.open(chat, shown: rows.map(\.id), unread: rows[2].id) == .newest)
    #expect(!model.returnsToNewest(chat))
}

@MainActor @Test func sendAsNextMessageMarksChatScrollPersonSent() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Worker", backend: .mock)
    let bubble = ChatMessage(role: .user, content: "Follow up", metadata: [SteerKey.steer: "failed"])
    bot.messages = [bubble]
    store.bots = [bot]
    // Simulate a running turn so sendAsNextMessage queues rather than dispatching immediately.
    let turn = store.beginTurn(in: bot, bot: bot, assistant: ChatMessage(role: .assistant, content: "", isStreaming: true))
    defer { store.endTurn(turn.token) }
    #expect(store.sendAsNextMessage(bubble))
    #expect(store.chatScroll.returnsToNewest(bot.id))
}

@MainActor @Test func explicitRevealAndScrollPastEdgeForwardPagingSnapToLatest() async {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let rows = (0..<260).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "row \($0)") }
    let bot = Bot(name: "Worker", backend: .mock, messages: rows)
    store.bots = [bot]
    let order = rows.map(\.id)
    let viewport = ChatViewport(), scroller = RecordingScroller(), adjuster = RecordingScrollAdjuster()
    viewport.show(bot.id, order: order, model: store.chatScroll, rows: rows)
    viewport.attach(scroller)
    viewport.attachScrollAdjuster(adjuster)
    #expect(viewport.destination == .latest && !viewport.hasLater)

    // Explicit reveal navigates directly to the older message with hasLater == true.
    let request = ChatMessageLocation(conversation: bot.id, message: rows[5].id)
    store.scrollTarget = request
    await viewport.reveal(request, in: store)
    #expect(viewport.destination == .row(rows[5].id, .center) && viewport.hasLater && viewport.range == 0..<ChatViewport.pageSize)
    #expect(store.scrollTarget == nil)

    // Settle on the older page, then scroll down within prefetchMargin: grows forward by +80 in place without evicting the top.
    viewport.measured(ChatVisibleRows(rows: [
        order[5]: CGRect(x: 0, y: -3200, width: 400, height: 80),
        order[110]: CGRect(x: 0, y: 100, width: 400, height: 80),
    ], start: -3500, bottom: 1100, height: 600))
    await viewport.position(proxy: scroller)
    #expect(store.chatScroll.jumpLabel(bot.id) == "Jump to latest")
    let revBefore = viewport.revision
    #expect(viewport.scrollPastEdge(delta: -4))
    #expect(viewport.range == 0..<(ChatViewport.pageSize + ChatViewport.loadBatch))
    #expect(viewport.revision == revBefore, "smooth forward prefetch does not force a scrollTo jump")
    #expect(viewport.hasLater)

    // Complete layout of the newly appended batch, then scroll down again to reach order.count cleanly.
    viewport.measured(ChatVisibleRows(rows: [order[110]: CGRect(x: 0, y: 100, width: 400, height: 80), order[199]: CGRect(x: 0, y: 3500, width: 400, height: 80)], start: -3500, bottom: 3580, height: 600))
    viewport.measured(ChatVisibleRows(rows: [order[190]: CGRect(x: 0, y: 100, width: 400, height: 80), order[199]: CGRect(x: 0, y: 820, width: 400, height: 80)], start: -6200, bottom: 900, height: 600))
    #expect(!viewport.hasLater && viewport.range == 0..<260, "scrolling downward in measured() also prefetches remaining rows")

    // Finish layout of the tail and scroll to the actual bottom: returns to .latest and clears Jump to latest.
    viewport.measured(ChatVisibleRows(rows: [order[190]: CGRect(x: 0, y: 100, width: 400, height: 80), order[259]: CGRect(x: 0, y: 2500, width: 400, height: 80)], start: -6200, bottom: 2580, height: 600))
    viewport.measured(ChatVisibleRows(rows: [order[255]: CGRect(x: 0, y: 200, width: 400, height: 80), order[259]: CGRect(x: 0, y: 520, width: 400, height: 80)], start: -8000, bottom: 600, height: 600))
    #expect(viewport.destination == .latest && !viewport.hasLater && viewport.range.upperBound == order.count)
    #expect(store.chatScroll.jumpLabel(bot.id) == nil)
}

@MainActor @Test func postLayoutGrowthAtLatestKeepsPinnedToBottomWithoutDetaching() async {
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport(), scroller = RecordingScroller()
    let ids = (0..<40).map { _ in UUID() }
    viewport.show(chat, order: ids, model: model)
    viewport.attach(scroller)

    // Initial placement during opening, followed by late Markdown/card expansion before settle().
    viewport.measured(ChatVisibleRows(rows: [ids[39]: CGRect(x: 0, y: 520, width: 400, height: 80)], start: -1000, bottom: 600, height: 600))
    let placedScrolls = scroller.toBottom
    #expect(placedScrolls == 1)
    viewport.measured(ChatVisibleRows(rows: [ids[39]: CGRect(x: 0, y: 600, width: 400, height: 140)], start: -1000, bottom: 740, height: 600))
    #expect(scroller.toBottom == placedScrolls + 1, "expansion before settle re-scrolls to bottom")
    #expect(model.positions[chat] == nil && model.jumpLabel(chat) == nil && model.follows(chat))

    // Settle and verify slight floating-bar / sub-pixel inset (<= 12pt) does not detach from bottom.
    await viewport.position(proxy: scroller)
    viewport.measured(ChatVisibleRows(rows: [ids[39]: CGRect(x: 0, y: 530, width: 400, height: 80)], start: -1000, bottom: 610, height: 600))
    #expect(model.positions[chat] == nil && model.jumpLabel(chat) == nil && model.follows(chat))

    // Post-settle growth pushes bottom past height + 12: stays pinned to bottom without recording a mid-chat position.
    let beforeGrowth = scroller.toBottom
    viewport.measured(ChatVisibleRows(rows: [ids[39]: CGRect(x: 0, y: 530, width: 400, height: 220)], start: -1000, bottom: 750, height: 600))
    #expect(scroller.toBottom == beforeGrowth + 1)
    #expect(model.positions[chat] == nil && model.jumpLabel(chat) == nil && model.follows(chat))

    // Manual scroll up translates start and bottom together: must NOT yank back down and must show Jump to latest.
    let beforeManualUp = scroller.toBottom
    viewport.personScrolled(delta: 4)
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -700, bottom: 1050, height: 600))
    #expect(scroller.toBottom == beforeManualUp)
    #expect(model.jumpLabel(chat) == "Jump to latest" && !model.follows(chat))
}

@MainActor @Test func earlyUpwardPrefetchPrependsInPlaceWithExactAnchorCompensation() async {
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    let scroller = RecordingScroller(), adjuster = RecordingScrollAdjuster()
    let rows = (0..<200).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "Message \($0)") }
    let order = rows.map(\.id)
    model.viewportHeight = 700
    viewport.show(chat, order: order, model: model, rows: rows)
    viewport.attach(scroller)
    viewport.attachScrollAdjuster(adjuster)
    // Opens immediately with 120 rows mounted (80..<200), not 4-8.
    #expect(viewport.range == 80..<200 && viewport.hasEarlier && !viewport.hasLater)

    // Settle at the bottom.
    await viewport.position(proxy: scroller)
    viewport.measured(ChatVisibleRows(rows: [order[195]: CGRect(x: 0, y: 500, width: 400, height: 80)], start: -4500, bottom: 700, height: 700))

    // User scrolls up: still well outside prefetchMargin (margin = max(700*1.5, 1000) = 1050), no prefetch yet.
    viewport.personScrolled(delta: 12)
    viewport.measured(ChatVisibleRows(rows: [order[140]: CGRect(x: 0, y: 120, width: 400, height: 80)], start: -2400, bottom: 2800, height: 700))
    #expect(!viewport.scrollPastEdge(delta: 12))
    #expect(viewport.range == 80..<200)

    // User approaches within prefetchMargin (start = -950 > -1050), long BEFORE hitting top >= -2.
    let anchorID = order[92]
    viewport.measured(ChatVisibleRows(rows: [anchorID: CGRect(x: 0, y: 140, width: 400, height: 80)], start: -1100, bottom: 4100, height: 700))
    viewport.measured(ChatVisibleRows(rows: [anchorID: CGRect(x: 0, y: 140, width: 400, height: 80)], start: -950, bottom: 4250, height: 700))
    // Prepended +80 messages in place (0..<200) WITHOUT evicting the tail (`hasLater` stays false) and WITHOUT calling scrollTo!
    #expect(viewport.range == 0..<200 && !viewport.hasEarlier && !viewport.hasLater)
    #expect(viewport.isPrefetchPending)
    #expect(scroller.rowScrolls.isEmpty)

    // An intermediate pre-mount frame arrives where trackpad inertia moved the anchor naturally by +18pt before new rows laid out.
    viewport.measured(ChatVisibleRows(rows: [anchorID: CGRect(x: 0, y: 158, width: 400, height: 80)], start: -932, bottom: 4268, height: 700))
    #expect(viewport.isPrefetchPending, "waits until newly prepended row 0 appears in layout")
    #expect(adjuster.deltas.isEmpty)

    // Now SwiftUI lays out the 80 prepended rows (total height 3200pt): row 0 appears and anchor row shifts from 158 to 3358.
    viewport.measured(ChatVisibleRows(rows: [
        order[0]: CGRect(x: 0, y: -932, width: 400, height: 40),
        anchorID: CGRect(x: 0, y: 3358, width: 400, height: 80),
    ], start: -932, bottom: 7468, height: 700))
    #expect(!viewport.isPrefetchPending)
    #expect(viewport.lastCompensationDelta == 3200)
    #expect(adjuster.deltas == [3200], "scrolls NSScrollView down by exact +3200pt so anchor row stays locked at y=158")
    #expect(scroller.rowScrolls.isEmpty, "never fights inertia with proxy.scrollTo when NSScrollView adjuster is attached")
}

@MainActor @Test func growingBeyondMaxWindowSizeTrimsOnlyFarOffScreenRows() async {
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    let scroller = RecordingScroller(), adjuster = RecordingScrollAdjuster()
    let rows = (0..<600).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "Row \($0)") }
    let order = rows.map(\.id)
    model.viewportHeight = 700
    viewport.show(chat, order: order, model: model, rows: rows)
    viewport.attach(scroller)
    viewport.attachScrollAdjuster(adjuster)
    await viewport.position(proxy: scroller)
    #expect(viewport.range == 480..<600)

    // Scroll up 3 batches: grows to 240..<600 (360 == maxWindowSize) with ZERO bottom eviction.
    viewport.personScrolled(delta: 20)
    let steps: [(anchor: Int, expectedNew: Int, expectedRange: Range<Int>)] = [
        (490, 400, 400..<600),
        (410, 320, 320..<600),
        (330, 240, 240..<600),
    ]
    for (idx, step) in steps.enumerated() {
        viewport.measured(ChatVisibleRows(rows: [order[step.anchor]: CGRect(x: 0, y: 120, width: 400, height: 60)], start: -900, bottom: 5000, height: 700))
        if idx == 0 {
            // First measure had no previous height, so wheel scroll triggers the prefetch.
            #expect(viewport.scrollPastEdge(delta: 10))
        }
        #expect(viewport.range == step.expectedRange && !viewport.hasLater)
        viewport.measured(ChatVisibleRows(rows: [
            order[step.expectedNew]: CGRect(x: 0, y: -900, width: 400, height: 60),
            order[step.anchor]: CGRect(x: 0, y: 3120, width: 400, height: 60),
        ], start: -900, bottom: 8000, height: 700))
        #expect(!viewport.isPrefetchPending)
    }

    // 4th upward batch exceeds maxWindowSize (360): trims far-off bottom rows cleanly while keeping >= 120 rows below viewport.
    let visibleRow = 250
    viewport.measured(ChatVisibleRows(rows: [order[visibleRow]: CGRect(x: 0, y: 120, width: 400, height: 60)], start: -800, bottom: 12000, height: 700))
    #expect(viewport.range == 160..<520, "trimmed only far-away bottom 520..<600 to stay at maxWindowSize (360)")
    #expect(viewport.range.count == ChatViewport.maxWindowSize)
    #expect(viewport.range.upperBound - visibleRow >= ChatViewport.minKeepBeyondViewport)
    #expect(viewport.hasLater)

    // Complete layout of 160..<520 (row 599 evicted, row 160 mounted).
    viewport.measured(ChatVisibleRows(rows: [
        order[160]: CGRect(x: 0, y: -800, width: 400, height: 60),
        order[visibleRow]: CGRect(x: 0, y: 3120, width: 400, height: 60),
    ], start: -800, bottom: 10000, height: 700))
    #expect(!viewport.isPrefetchPending)

    // Reverse direction and scroll down near upperBound: grows downward to 240..<600, trimming far-off top 160..<240 and compensating negative deltaY!
    let lowerVisible = 505
    viewport.measured(ChatVisibleRows(rows: [order[lowerVisible]: CGRect(x: 0, y: 200, width: 400, height: 60)], start: -10000, bottom: 1100, height: 700))
    #expect(viewport.range == 240..<600 && !viewport.hasLater)
    #expect(lowerVisible - viewport.range.lowerBound >= ChatViewport.minKeepBeyondViewport)
    // Trimming 80 rows from the top shifts lowerVisible UP by -2800pt (200 -> -2600).
    viewport.measured(ChatVisibleRows(rows: [
        order[lowerVisible]: CGRect(x: 0, y: -2600, width: 400, height: 60),
        order[599]: CGRect(x: 0, y: 1200, width: 400, height: 60),
    ], start: -7200, bottom: 1260, height: 700))
    #expect(!viewport.isPrefetchPending)
    #expect(viewport.lastCompensationDelta == -2800)
    #expect(adjuster.deltas.last == -2800, "compensates upward shift when top rows are trimmed")
}

@MainActor @Test func momentumSuppressionOnlyAppliesAtHardEdgeWhileSettling() async {
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    let scroller = RecordingScroller(), adjuster = RecordingScrollAdjuster()
    let rows = (0..<300).map { ChatMessage(role: .assistant, content: "Row \($0)") }
    let order = rows.map(\.id)
    viewport.show(chat, order: order, model: model, rows: rows)
    viewport.attach(scroller)
    viewport.attachScrollAdjuster(adjuster)

    // Unsettled at hard top edge: momentum is suppressed, non-momentum finger tracking is NOT.
    viewport.measured(ChatVisibleRows(rows: [order[180]: CGRect(x: 0, y: 20, width: 400, height: 60)], start: 0, bottom: 4000, height: 700))
    #expect(viewport.handleScrollWheel(delta: 15, isMomentum: true), "suppresses momentum at hard edge while unsettled")
    #expect(!viewport.handleScrollWheel(delta: 15, isMomentum: false), "never suppresses direct non-momentum scroll")

    // Settle: normal scrolling inside buffer (even with momentum) is NEVER swallowed.
    await viewport.position(proxy: scroller)
    viewport.personScrolled(delta: 10)
    viewport.measured(ChatVisibleRows(rows: [order[190]: CGRect(x: 0, y: 120, width: 400, height: 60)], start: -2500, bottom: 2500, height: 700))
    #expect(!viewport.handleScrollWheel(delta: 15, isMomentum: true))
    #expect(viewport.range == 180..<300)

    // Smooth early prefetch inside buffer (start = -900, well below hard top seam -2): triggers prepend WITHOUT swallowing momentum!
    viewport.measured(ChatVisibleRows(rows: [order[190]: CGRect(x: 0, y: 120, width: 400, height: 60)], start: -900, bottom: 4100, height: 700))
    #expect(!viewport.handleScrollWheel(delta: 15, isMomentum: true), "early prefetch lets native macOS momentum glide uninterrupted")
    #expect(viewport.range == 100..<300 && viewport.isPrefetchPending)
    // Subsequent momentum events while still inside buffer (-850 < -2) are still NOT swallowed.
    viewport.measured(ChatVisibleRows(rows: [order[190]: CGRect(x: 0, y: 170, width: 400, height: 60)], start: -850, bottom: 4150, height: 700))
    #expect(!viewport.handleScrollWheel(delta: 15, isMomentum: true))

    // Violent flick slams into hard top seam (start = 0 >= -2) while prepend is still pending: momentum IS suppressed!
    viewport.measured(ChatVisibleRows(rows: [order[190]: CGRect(x: 0, y: 20, width: 400, height: 60)], start: 0, bottom: 5000, height: 700))
    #expect(viewport.handleScrollWheel(delta: 15, isMomentum: true), "suppresses residual momentum slammed against hard seam while prepend settles")
    #expect(!viewport.handleScrollWheel(delta: 15, isMomentum: false), "direct user gesture is never blocked")

    // Once the prepend mounts and compensates (shifting start from 0 to -3000), scrolling resumes with zero suppression.
    viewport.measured(ChatVisibleRows(rows: [
        order[100]: CGRect(x: 0, y: 0, width: 400, height: 60),
        order[190]: CGRect(x: 0, y: 3020, width: 400, height: 60),
    ], start: 0, bottom: 8000, height: 700))
    #expect(!viewport.isPrefetchPending)
    #expect(adjuster.deltas == [3000])
    #expect(!viewport.handleScrollWheel(delta: 15, isMomentum: true))
}

@MainActor @Test func nsScrollViewAdjustVerticalScrollWorksForFlippedAndUnflippedClipViews() {
    final class FlippedClipView: NSClipView {
        override var isFlipped: Bool { true }
    }
    final class FlippedDocView: NSView {
        override var isFlipped: Bool { true }
    }

    // Flipped clip view (y increases downward): positive deltaY increases origin.y.
    let flippedScroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
    flippedScroll.contentView = FlippedClipView(frame: flippedScroll.bounds)
    flippedScroll.documentView = FlippedDocView(frame: NSRect(x: 0, y: 0, width: 400, height: 5000))
    flippedScroll.contentView.scroll(to: NSPoint(x: 0, y: 500))
    let appliedFlipped = flippedScroll.adjustVerticalScroll(by: 1200)
    #expect(appliedFlipped == 1200)
    #expect(flippedScroll.contentView.bounds.origin.y == 1700)

    // Non-flipped clip view (y increases upward): positive deltaY decreases origin.y.
    let normalScroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
    normalScroll.documentView = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 5000))
    normalScroll.contentView.scroll(to: NSPoint(x: 0, y: 3000))
    let appliedNormal = normalScroll.adjustVerticalScroll(by: 1200)
    #expect(appliedNormal == 1200)
    #expect(normalScroll.contentView.bounds.origin.y == 1800)
}

@MainActor @Test func switchingBetweenBotsRetainsExpandedScrollBufferAndIncludesNewTailMessages() async {
    let model = ChatScrollModel()
    model.viewportHeight = 700
    let botA = UUID(), botB = UUID()
    var rowsA = (0..<300).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "Bot A message \($0)") }
    let rowsB = (0..<200).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "Bot B message \($0)") }

    // Open Bot A: starts with tail page 180..<300 (120 rows).
    let viewport = ChatViewport(), scroller = RecordingScroller(), adjuster = RecordingScrollAdjuster()
    viewport.show(botA, order: rowsA.map(\.id), model: model, rows: rowsA)
    viewport.attach(scroller)
    viewport.attachScrollAdjuster(adjuster)
    await viewport.position(proxy: scroller)
    #expect(viewport.range == 180..<300)

    // Scroll up in Bot A to expand buffer to 200 messages (100..<300).
    viewport.personScrolled(delta: 20)
    viewport.measured(ChatVisibleRows(rows: [rowsA[190].id: CGRect(x: 0, y: 120, width: 400, height: 60)], start: -900, bottom: 4200, height: 700))
    #expect(viewport.scrollPastEdge(delta: 10))
    #expect(viewport.range == 100..<300 && !viewport.hasLater)
    #expect(model.cachedBuffers[botA]?.anchorFirstID == rowsA[100].id)
    #expect(model.cachedBuffers[botA]?.count == 200)

    // Switch to Bot B (and simulate AppStore calling toBottom on chat switch).
    model.toBottom(botB)
    viewport.show(botB, order: rowsB.map(\.id), model: model, rows: rowsB)
    #expect(viewport.range == 80..<200)
    #expect(model.cachedBuffers[botA]?.count == 200, "switching to another bot preserves Bot A's cached buffer")

    // While away, 5 new messages arrive in Bot A.
    let newTail = (300..<305).map { ChatMessage(role: .assistant, content: "New arrival \($0)") }
    rowsA.append(contentsOf: newTail)

    // Switch back to Bot A (even on a brand-new ChatViewport instance, as SwiftUI .id(bot.id) recreates it).
    model.toBottom(botA)
    let reopenedViewport = ChatViewport()
    reopenedViewport.show(botA, order: rowsA.map(\.id), model: model, rows: rowsA)
    #expect(reopenedViewport.destination == .latest && !reopenedViewport.hasLater)
    #expect(reopenedViewport.range == 100..<305, "preserves all 200 previously loaded rows plus the 5 new tail arrivals without shrinking")
    #expect(reopenedViewport.range.count == 205)

    // Even if Bot A's buffer exceeded maxWindowSize when adding far-later messages, restoring clamps cleanly to maxWindowSize from the tail.
    let manyMore = (305..<600).map { ChatMessage(role: .assistant, content: "Burst \($0)") }
    rowsA.append(contentsOf: manyMore)
    let clampedViewport = ChatViewport()
    clampedViewport.show(botA, order: rowsA.map(\.id), model: model, rows: rowsA)
    #expect(clampedViewport.destination == .latest && !clampedViewport.hasLater)
    #expect(clampedViewport.range == (rowsA.count - ChatViewport.maxWindowSize)..<rowsA.count)
    #expect(clampedViewport.range.count == ChatViewport.maxWindowSize)
}

@MainActor @Test func cachedScrollBuffersEnforceLRUCapAcrossManyConversations() {
    let model = ChatScrollModel()
    let total = ChatScrollModel.maxCachedBuffers + 8
    let chats = (0..<total).map { _ in UUID() }
    let anchors = (0..<total).map { _ in UUID() }

    // Fill cache to capacity (32 conversations).
    for i in 0..<ChatScrollModel.maxCachedBuffers {
        model.rememberBuffer(chats[i], firstID: anchors[i], count: 160 + i)
    }
    #expect(model.cachedBuffers.count == ChatScrollModel.maxCachedBuffers)

    // Touch chat[0] so it becomes most-recently-used and survives eviction.
    #expect(model.cachedBuffer(for: chats[0])?.anchorFirstID == anchors[0])

    // Insert 8 more conversations: oldest untouched ones (chats[1...8]) are evicted; chats[0] survives.
    for i in ChatScrollModel.maxCachedBuffers..<total {
        model.rememberBuffer(chats[i], firstID: anchors[i], count: 200)
    }
    #expect(model.cachedBuffers.count == ChatScrollModel.maxCachedBuffers)
    #expect(model.cachedBuffers[chats[0]]?.anchorFirstID == anchors[0], "recently accessed conversation stays cached")
    for evicted in 1...8 {
        #expect(model.cachedBuffers[chats[evicted]] == nil, "LRU evicts least recently used conversation \(evicted)")
    }
    for recent in ChatScrollModel.maxCachedBuffers..<total {
        #expect(model.cachedBuffers[chats[recent]]?.anchorFirstID == anchors[recent])
    }
}

@MainActor @Test func switchingConversationsClearsArchivePageAndAdvancesRevision() {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let botA = UUID()
    let botB = UUID()
    let rowsA = (0..<10).map { ChatMessage(role: .assistant, content: "A\($0)") }
    let rowsB = (0..<10).map { ChatMessage(role: .assistant, content: "B\($0)") }

    viewport.show(botA, order: rowsA.map(\.id), model: model, rows: rowsA)
    let archived = ArchivedMessage(id: "arch-1", seq: 1, role: "assistant", author: "BotA",
                                   text: "Imported message", timestamp: .now, hidden: false, channel: "chat", to: nil)
    viewport.showArchive(GrokHistoryPage(messages: [archived], index: 0))
    #expect(viewport.archivePage?.key == "arch-1")
    let revBeforeSwitch = viewport.revision

    viewport.show(botB, order: rowsB.map(\.id), model: model, rows: rowsB)
    #expect(viewport.archivePage == nil)
    #expect(viewport.revision > revBeforeSwitch)
}

@MainActor @Test func chatRowRegistryProvidesO1FrameAndBinarySearchRowLookup() throws {
    _ = NSApplication.shared
    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 400, height: 400),
        styleMask: [.borderless],
        backing: .buffered,
        defer: true
    )
    window.isReleasedWhenClosed = false
    defer { window.close() }

    final class FlippedDocView: NSView {
        override var isFlipped: Bool { true }
    }

    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 400))
    let doc = FlippedDocView(frame: NSRect(x: 0, y: 0, width: 400, height: 5000))
    scroll.documentView = doc
    window.contentView = scroll

    let registry = ChatRowRegistry()
    let order = (0..<50).map { _ in UUID() }
    var rowViews: [ChatRowAnchorNSView] = []
    for (idx, id) in order.enumerated() {
        let row = ChatRowAnchorNSView(frame: NSRect(x: 0, y: CGFloat(idx) * 100, width: 400, height: 100))
        row.rowID = id
        row.registry = registry
        doc.addSubview(row)
        registry.register(row, for: id)
        rowViews.append(row)
    }

    scroll.contentView.scroll(to: NSPoint(x: 0, y: 2250))
    scroll.reflectScrolledClipView(scroll.contentView)
    window.layoutIfNeeded()

    let firstVisible = registry.firstVisibleRowID(in: order, range: 0..<50, clipView: scroll.contentView, viewportHeight: 400)
    #expect(firstVisible == order[22], "row 22 (2200..<2300) is first row intersecting scrolled viewport 2250..<2650")

    let frame24 = try #require(registry.frame(for: order[24], in: scroll.contentView))
    #expect(abs(frame24.minY - 150) < 0.5 && abs(frame24.height - 100) < 0.5)

    // In NSWindow bottom-left coordinates (clip is at window 0..<400 and flipped vertically):
    // clipView y=150..250 corresponds to window y=150..250 (center at 200 inside flipped view).
    let winPt = scroll.contentView.convert(NSPoint(x: 100, y: 2450), to: nil)
    #expect(registry.rowID(atWindowPoint: winPt, order: order, range: 0..<50) == order[24])

    // Unregistering with a stale view instance does not remove a newly registered view for the same ID.
    let staleView = ChatRowAnchorNSView(frame: .zero)
    registry.unregister(staleView, for: order[24])
    #expect(registry.contains(order[24]))
    registry.unregister(rowViews[24], for: order[24])
    #expect(!registry.contains(order[24]))
}

@MainActor @Test func chatViewportDeferralRespectsUpgradedRangeAndTrailingRow() {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let bot = UUID()
    let rows = (0..<120).map { i in
        ChatMessage(role: .assistant, content: String(repeating: "Line \(i) with markdown content.\n", count: 10))
    }
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)
    #expect(viewport.deferNonTailTextViews)
    let lastIdx = rows.count - 1
    #expect(!viewport.isTextViewDeferred(at: lastIdx, lastShownIndex: lastIdx))
    let earlierMountedIdx = viewport.mountedRange.lowerBound
    if earlierMountedIdx < lastIdx {
        #expect(viewport.isTextViewDeferred(at: earlierMountedIdx, lastShownIndex: lastIdx))
    }
}

@MainActor @Test func chatViewportShowSameConversationDoesNotCrashWhenScrolledUpWithEmptyUpgradedRange() {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
    let observer = ChatScrollObserverNSView()
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let bot = UUID()
    var rows = (0..<120).map { i in
        ChatMessage(role: .assistant, content: String(repeating: "Line \(i) with markdown content.\n", count: 10))
    }
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)
    #expect(viewport.deferNonTailTextViews)

    // Jump to an earlier row so mountedRange is bounded away from the tail (0..<maxMountedWindow),
    // then slide earlier while deferNonTailTextViews can leave upgradedRange empty/stale.
    viewport.jump(to: rows[20].id)
    #expect(viewport.range == 0..<120)
    #expect(viewport.mountedRange == 4..<(4 + ChatViewport.maxMountedWindow))

    // Simulate a new message arriving while scrolled up, with a stale/removed tail row.
    rows.removeLast()
    rows.append(ChatMessage(role: .assistant, content: "Fresh streaming message"))
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)
    #expect(viewport.mountedRange.lowerBound <= viewport.mountedRange.upperBound)
    #expect(viewport.upgradedRange.lowerBound <= viewport.upgradedRange.upperBound)
}

@MainActor @Test func chatViewportPreservesMountedWindowWhenScrolledUpAndNewMessageArrives() {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
    let observer = ChatScrollObserverNSView()
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let bot = UUID()
    var rows = (0..<120).map { ChatMessage(role: .assistant, content: "Message \($0)") }
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)

    // Scroll up to the start of the 120-row page so range=0..<120, mountedRange=0..<maxMountedWindow.
    viewport.jump(to: rows[0].id)
    viewport.personScrolled(delta: 20)
    #expect(viewport.range == 0..<120)
    #expect(viewport.mountedRange == 0..<ChatViewport.maxMountedWindow)
    #expect(!viewport.hasEarlier)
    #expect(!viewport.hasLater)
    #expect(!viewport.hasMountedEarlier)
    #expect(viewport.hasMountedLater)

    // A new message arrives while the user is reading rows 0..<maxMountedWindow.
    rows.append(ChatMessage(role: .assistant, content: "New arrival 120"))
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)

    // Must preserve the user's mounted window (0..<maxMountedWindow) instead of snapping to the tail.
    #expect(viewport.mountedRange == 0..<ChatViewport.maxMountedWindow)
    #expect(!viewport.hasMountedEarlier)
    #expect(viewport.hasMountedLater)
}

@MainActor @Test func chatViewportGatingPropertiesTrackBoundedMountedWindow() {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
    let observer = ChatScrollObserverNSView()
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let bot = UUID()
    let rows = (0..<120).map { ChatMessage(role: .assistant, content: "Message \($0)") }
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)
    viewport.latest()

    // At tail: range=0..<120, mountedRange=56..<120.
    // Even though hasEarlier is false (range.lowerBound == 0), hasMountedEarlier is true,
    // so GrokHistoryView must NOT render above row 56.
    #expect(!viewport.hasEarlier)
    #expect(viewport.hasMountedEarlier)
    #expect(!viewport.hasLater)
    #expect(!viewport.hasMountedLater)

    // At head of page: range=0..<120, mountedRange=0..<64.
    // Even though hasLater is false (range.upperBound == 120), hasMountedLater is true,
    // so ChatBottomApprovals / GroupChatView reviewTray must keep showing pending approvals.
    viewport.jump(to: rows[0].id)
    #expect(!viewport.hasEarlier)
    #expect(!viewport.hasMountedEarlier)
    #expect(!viewport.hasLater)
    #expect(viewport.hasMountedLater)
}

@MainActor @Test func chatViewportLiveScrollSeparatesFromNonLiveFallbackTimer() async throws {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
    let observer = ChatScrollObserverNSView()
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let bot = UUID()
    let rows = (0..<40).map { ChatMessage(role: .assistant, content: "Message \($0)") }
    viewport.show(bot, order: rows.map(\.id), model: model, rows: rows)

    viewport.liveScrollBegan()
    #expect(viewport.inLiveScroll)
    #expect(viewport.isActivelyScrolling)

    // Simulate wheel/bounds activity during live scroll and pause longer than the 140ms non-live fallback.
    _ = viewport.handleScrollWheel(delta: 10, isMomentum: false)
    try await Task.sleep(for: .milliseconds(200))
    #expect(viewport.inLiveScroll)
    #expect(viewport.isActivelyScrolling, "finger pause during live scroll must not prematurely clear isActivelyScrolling")

    viewport.liveScrollEnded()
    #expect(!viewport.inLiveScroll)
    #expect(!viewport.isActivelyScrolling)

    // Non-live scroll (e.g. discrete wheel without willStartLiveScrollNotification) uses the 140ms settle timer.
    _ = viewport.handleScrollWheel(delta: 10, isMomentum: false)
    #expect(!viewport.inLiveScroll)
    #expect(viewport.isActivelyScrolling)
    try await Task.sleep(for: .milliseconds(220))
    #expect(!viewport.isActivelyScrolling, "non-live scroll must settle after the 140ms fallback timer")
}

private final class ChatScrollFlippedView: NSView {
    override var isFlipped: Bool { true }
}

@MainActor @Test func messageSelectionHorizontalOnlyNestedScrollViewDoesNotBlockVerticalScrollUp() {
    _ = NSApplication.shared
    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 500, height: 400),
        styleMask: [.borderless],
        backing: .buffered,
        defer: false
    )
    window.isReleasedWhenClosed = false
    defer {
        window.contentView = nil
        window.close()
    }

    let outer = NSScrollView(frame: NSRect(x: 0, y: 0, width: 500, height: 400))
    let doc = ChatScrollFlippedView(frame: NSRect(x: 0, y: 0, width: 500, height: 1200))
    outer.documentView = doc

    // Horizontal-only nested scroll view (like a Markdown table or code block): wider than clip, fits vertically.
    let horizontalNested = NSScrollView(frame: NSRect(x: 20, y: 20, width: 460, height: 120))
    horizontalNested.documentView = ChatScrollFlippedView(frame: NSRect(x: 0, y: 0, width: 900, height: 120))
    doc.addSubview(horizontalNested)

    // Vertically scrollable nested scroll view: taller than clip.
    let verticalNested = NSScrollView(frame: NSRect(x: 20, y: 180, width: 460, height: 120))
    verticalNested.documentView = ChatScrollFlippedView(frame: NSRect(x: 0, y: 0, width: 460, height: 400))
    doc.addSubview(verticalNested)

    window.contentView = outer
    outer.layoutSubtreeIfNeeded()

    #expect(!MessageSelection.canScrollVertically(horizontalNested))
    #expect(MessageSelection.canScrollVertically(verticalNested))

    let selection = MessageSelection()
    let ptOverHorizontal = doc.convert(NSPoint(x: 100, y: 80), to: nil)
    let ptOverVertical = doc.convert(NSPoint(x: 100, y: 240), to: nil)

    #expect(!selection.hasNestedScrollView(in: outer.contentView, windowPoint: ptOverHorizontal, excluding: outer),
            "Horizontal-only nested NSScrollViews must not suppress transcript vertical scroll-up handling")
    #expect(selection.hasNestedScrollView(in: outer.contentView, windowPoint: ptOverVertical, excluding: outer),
            "Vertically scrollable nested NSScrollViews must still be excluded from outer transcript wheel capture")
}

@MainActor @Test func chatViewportLiveUpwardBoundsScrollMarksPersonScrolledUpAndPreventsSnapBack() async throws {
    _ = NSApplication.shared
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let bot = UUID()
    let rows = (0..<24).map { ChatMessage(role: .assistant, content: "Message \($0)") }
    let order = rows.map(\.id)

    let rowHeight: CGFloat = 100
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 400))
    let doc = ChatScrollFlippedView(frame: NSRect(x: 0, y: 0, width: 420, height: CGFloat(rows.count) * rowHeight))
    scroll.documentView = doc

    let observer = ChatScrollObserverNSView(frame: doc.bounds)
    doc.addSubview(observer)
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 420, height: 400),
        styleMask: [.borderless],
        backing: .buffered,
        defer: false
    )
    window.isReleasedWhenClosed = false
    window.contentView = scroll
    defer {
        window.contentView = nil
        window.close()
    }

    viewport.show(bot, order: order, model: model, rows: rows)
    for (idx, id) in order.enumerated() where viewport.mountedRange.contains(idx) {
        let anchor = ChatRowAnchorNSView(frame: NSRect(x: 0, y: CGFloat(idx) * rowHeight, width: 420, height: rowHeight))
        anchor.rowID = id
        anchor.registry = viewport.rowRegistry
        doc.addSubview(anchor)
        viewport.rowRegistry.register(anchor, for: id)
    }

    // Place at .latest and let it settle at the bottom.
    viewport.scrollGeometryChanged(source: .layout)
    try await waitUntil(timeout: .seconds(2)) { viewport.settled }
    #expect(viewport.settled)
    #expect(abs(scroll.contentView.bounds.minY - 2000) <= 1)
    #expect(!model.scrolledUp(bot))
    #expect(model.follows(bot))

    // Simulate a live user scroll upward whose scroll-wheel event bypassed MessageSelection.handle
    // (only boundsDidChange fires during live scroll).
    viewport.liveScrollBegan()
    scroll.contentView.scroll(to: NSPoint(x: 0, y: 1800))
    scroll.reflectScrolledClipView(scroll.contentView)
    viewport.scrollGeometryChanged(source: .bounds)

    #expect(model.scrolledUp(bot), "Live upward scroll in scrollGeometryChanged(source: .bounds) must mark personScrolledUp")
    #expect(!model.follows(bot))
    #expect(model.away[bot] != nil)
    #expect(abs(scroll.contentView.bounds.minY - 1800) <= 1, "Transcript must stay at user's scrolled-up offset and not snap back to bottom")
    viewport.liveScrollEnded()
}

@MainActor @Test func chatViewportPlaceInLayoutSettlesLatestAndPoolRevealSettlesPlacedRevision() async throws {
    _ = NSApplication.shared
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let botA = UUID()
    let rowsA = (0..<20).map { ChatMessage(role: .assistant, content: "Alpha \($0)") }

    let rowHeight: CGFloat = 100
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 400))
    let doc = ChatScrollFlippedView(frame: NSRect(x: 0, y: 0, width: 420, height: CGFloat(rowsA.count) * rowHeight))
    scroll.documentView = doc

    let observer = ChatScrollObserverNSView(frame: doc.bounds)
    doc.addSubview(observer)
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 420, height: 400),
        styleMask: [.borderless],
        backing: .buffered,
        defer: false
    )
    window.isReleasedWhenClosed = false
    window.contentView = scroll
    defer {
        window.contentView = nil
        window.close()
    }

    // 1. placeInLayoutFromRegistry settles .latest even when SwiftUI position(proxy:) never runs.
    viewport.show(botA, order: rowsA.map(\.id), model: model, rows: rowsA)
    #expect(!viewport.settled)
    viewport.scrollGeometryChanged(source: .layout)
    try await waitUntil(timeout: .seconds(2)) { viewport.settled }
    #expect(viewport.settled, "placeInLayoutFromRegistry must settle .latest without requiring waitingForRow != nil")
    #expect(abs(scroll.contentView.bounds.minY - 1600) <= 1)

    // 2. setPoolActive(true) settles synchronously when placed == revision && !settled.
    viewport.setPoolActive(false)
    let botB = UUID()
    let rowsB = (0..<20).map { ChatMessage(role: .assistant, content: "Beta \($0)") }
    viewport.show(botB, order: rowsB.map(\.id), model: model, rows: rowsB)
    #expect(!viewport.settled)
    viewport.setPoolActive(true)
    #expect(viewport.settled, "setPoolActive(true) must settle immediately when placed == revision && !settled")
}

@MainActor private final class CountingScrollProxy: ChatScrolling {
    var scrollToCount = 0
    func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) {
        scrollToCount += 1
    }
}

@MainActor @Test func chatViewportNonLiveUpwardBoundsScrollUnpinsAndBlocksStreamingSnapBack() async throws {
    _ = NSApplication.shared
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let proxy = CountingScrollProxy()
    let bot = UUID()
    let rows = (0..<24).map { ChatMessage(role: .assistant, content: "Message \($0)") }
    let order = rows.map(\.id)

    let rowHeight: CGFloat = 100
    let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 400))
    let doc = ChatScrollFlippedView(frame: NSRect(x: 0, y: 0, width: 420, height: CGFloat(rows.count) * rowHeight))
    scroll.documentView = doc

    let observer = ChatScrollObserverNSView(frame: doc.bounds)
    doc.addSubview(observer)
    viewport.attach(proxy)
    viewport.attachScrollObserver(observer, scrollView: scroll)

    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 420, height: 400),
        styleMask: [.borderless],
        backing: .buffered,
        defer: false
    )
    window.isReleasedWhenClosed = false
    window.contentView = scroll
    defer {
        window.contentView = nil
        window.close()
    }

    viewport.show(bot, order: order, model: model, rows: rows)
    for (idx, id) in order.enumerated() where viewport.mountedRange.contains(idx) {
        let anchor = ChatRowAnchorNSView(frame: NSRect(x: 0, y: CGFloat(idx) * rowHeight, width: 420, height: rowHeight))
        anchor.rowID = id
        anchor.registry = viewport.rowRegistry
        doc.addSubview(anchor)
        viewport.rowRegistry.register(anchor, for: id)
    }

    // Place at .latest and let it settle at the bottom.
    viewport.scrollGeometryChanged(source: .layout)
    try await waitUntil(timeout: .seconds(2)) { viewport.settled }
    #expect(viewport.settled)
    #expect(!viewport.inLiveScroll)
    #expect(abs(scroll.contentView.bounds.minY - 2000) <= 1)
    #expect(model.follows(bot))

    // 1. Simulate a discrete mouse wheel / Accessibility upward bounds scroll WITHOUT liveScrollBegan
    //    and WITHOUT MessageSelection.handle(.scrollWheel).
    scroll.contentView.scroll(to: NSPoint(x: 0, y: 1750))
    scroll.reflectScrolledClipView(scroll.contentView)
    viewport.scrollGeometryChanged(source: .bounds)

    #expect(model.scrolledUp(bot), "Non-liveScroll upward bounds movement must mark personScrolledUp")
    #expect(!model.follows(bot))
    #expect(model.away[bot] != nil)
    #expect(abs(scroll.contentView.bounds.minY - 1750) <= 1, "Transcript must not snap back to bottom")

    // 2. Simulate streaming tail growth (both layout growth and StreamingTailScrollFollower -> grew(proxy:)).
    doc.frame.size.height += 120
    observer.frame = doc.bounds
    viewport.scrollGeometryChanged(source: .layout)
    viewport.grew(proxy: proxy)
    #expect(abs(scroll.contentView.bounds.minY - 1750) <= 1, "Streaming layout/grew must never yank a scrolled-up transcript back to bottom")

    // 3. Return to bottom and verify bottom-anchored content shrink (AppKit clamping origin.y upward while
    //    bottom stays at viewport height) does NOT falsely mark personScrolledUp.
    model.toBottom(bot)
    let bottomY = doc.frame.height - scroll.contentView.bounds.height
    scroll.contentView.scroll(to: NSPoint(x: 0, y: bottomY))
    scroll.reflectScrolledClipView(scroll.contentView)
    viewport.scrollGeometryChanged(source: .settle)
    #expect(model.follows(bot))
    #expect(!model.scrolledUp(bot))

    // During text layout AppKit can clamp the clip before the SwiftUI observer shrinks.
    doc.frame.size.height -= 21
    scroll.contentView.scroll(to: NSPoint(x: 0, y: doc.frame.height - scroll.contentView.bounds.height))
    scroll.reflectScrolledClipView(scroll.contentView)
    viewport.scrollGeometryChanged(source: .bounds)
    #expect(model.follows(bot), "A stale observer during a document clamp must preserve tail following")
    observer.frame = doc.bounds
    viewport.scrollGeometryChanged(source: .layout)

    // Shrink document by 80pt and clamp clipView origin.y up by 80pt (simulating a collapsed card at bottom).
    doc.frame.size.height -= 80
    observer.frame = doc.bounds
    scroll.contentView.scroll(to: NSPoint(x: 0, y: doc.frame.height - scroll.contentView.bounds.height))
    scroll.reflectScrolledClipView(scroll.contentView)
    viewport.scrollGeometryChanged(source: .bounds)
    #expect(!model.scrolledUp(bot), "Bottom-anchored content shrink clamping bounds must not falsely unpin ChatPin")
    #expect(model.follows(bot))
}

@MainActor @Test func chatViewportGrewRespectsActiveScrollAndPoolState() async {
    let model = ChatScrollModel()
    let viewport = ChatViewport()
    let proxy = CountingScrollProxy()
    let bot = UUID()
    let ids = (0..<12).map { _ in UUID() }

    viewport.show(bot, order: ids, model: model)
    viewport.attach(proxy)
    await viewport.position(proxy: proxy)
    let baseline = proxy.scrollToCount

    // Active scrolling blocks grew(proxy:) from fighting the user's hand.
    viewport.liveScrollBegan()
    viewport.grew(proxy: proxy)
    #expect(proxy.scrollToCount == baseline, "grew(proxy:) must not fight active scrolling")
    viewport.liveScrollEnded()

    // Inactive warm-pool slot blocks grew(proxy:).
    viewport.setPoolActive(false)
    viewport.grew(proxy: proxy)
    #expect(proxy.scrollToCount == baseline, "Inactive pooled viewport must not auto-scroll on grew(proxy:)")

    // Reactivated and idle at bottom resumes auto-follow.
    viewport.setPoolActive(true)
    viewport.grew(proxy: proxy)
    #expect(proxy.scrollToCount == baseline + 1)
}
