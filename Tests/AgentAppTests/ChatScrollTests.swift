import Foundation
import Testing
import SwiftUI
@testable import AgentApp

// P50: chats open where they were left, with Jump to latest. The view-model only: no real scrolling, no sleeps.

@MainActor private func store(at url: URL) -> AppStore {
    AppStore(storeURL: url, autoStart: false, backendFactory: { _ in MockBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
}

@MainActor @Test func thePositionIsSavedPerConversationAndRestoredAfterARelaunch() throws {
    let url = temporaryStore(), first = store(at: url)
    let bot = Bot(name: "Alpha", backend: .herdr), group = GroupChat(name: "Team", memberIDs: [bot.id])
    let chat = (0..<6).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "line \($0)") }
    bot.messages = chat; group.messages = Array(chat.prefix(4).map { ChatMessage(role: $0.role, content: $0.content) })
    first.bots = [bot]; first.groups = [group]
    first.chatScroll.saw(bot.id, top: chat[2].id, atBottom: false)
    first.chatScroll.saw(group.id, top: group.messages[1].id, atBottom: false)
    first.chatScroll.saw(group.id, top: group.messages[1].id, atBottom: true)
    #expect(first.chatScroll.open(bot.id, shown: chat.map(\.id)) == .message(chat[2].id))
    #expect(first.chatScroll.open(group.id, shown: group.messages.map(\.id)) == .newest, "left at the bottom: opens at the newest")
    first.save()

    let second = store(at: url)
    #expect(second.chatScroll.positions == [bot.id: chat[2].id])
    #expect(second.chatScroll.open(bot.id, shown: second.bots[0].messages.map(\.id)) == .message(chat[2].id))
    #expect(second.chatScroll.jumpLabel(bot.id) == "Jump to latest", "reopened in the middle: the button shows")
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
    // While the opening scroll settles, what the view shows is not the user's position.
    _ = model.open(chat, shown: [row])
    model.saw(chat, top: nil, atBottom: true)
    #expect(model.jumpLabel(chat) == "Jump to latest · 3 new")
    model.opened(chat, top: row, atBottom: false)
    model.saw(chat, top: row, atBottom: true)
    #expect(model.jumpLabel(chat) == nil, "scrolling back down clears the count")
    model.saw(chat, top: row, atBottom: false)
    #expect(model.jumpLabel(chat) == "Jump to latest", "a new scroll-up starts at zero")
}

@MainActor @Test func sendingAndJumpToLatestGoToTheBottom() {
    let model = ChatScrollModel(), chat = UUID(), row = UUID()
    model.saw(chat, top: row, atBottom: false); model.arrived(chat, count: 4)
    model.toBottom(chat)
    #expect(model.jumpLabel(chat) == nil && model.positions[chat] == nil && model.arrived(chat, count: 1), "the sent message is followed")
    #expect(model.open(chat, shown: [row]) == .newest)
}

@MainActor @Test func longChatsLayOutTheSavedMessageAndJumpDirectlyToTheNewestPage() {
    let model = ChatScrollModel(), viewport = ChatViewport(), chat = UUID()
    let rows = (0..<486).map { _ in UUID() }
    model.saw(chat, top: rows[242], atBottom: false)
    viewport.show(chat, order: rows, model: model)
    #expect(viewport.range.contains(242))
    #expect(viewport.range.count <= ChatViewport.pageSize)
    viewport.latest()
    #expect(viewport.range.last == 485 && !viewport.hasLater && viewport.hasEarlier)
    let first = viewport.range.lowerBound
    viewport.earlier()
    #expect(viewport.range.last == first)
    viewport.later()
    #expect(viewport.range.first == first)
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

@MainActor @Test func theOpeningPageHoldsTheRowsThatFillTheViewByTheirText() {
    let short = (0..<80).map { ChatMessage(role: $0.isMultiple(of: 2) ? .user : .assistant, content: "line \($0)") }
    let ids = short.map(\.id)
    let store = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    store.viewportHeight = 600
    store.restore([chat.uuidString: ids[37].uuidString])
    viewport.show(chat, order: ids, model: store, rows: short)
    // The saved row opens at the top: its page starts with it. Short rows: a whole page.
    #expect(viewport.range == 37..<(37 + ChatViewport.pageSize))
    #expect(viewport.destination == .row(ids[37], .top))
    viewport.arrived(1)
    #expect(store.positions[chat] == ids[37] && store.away[chat] == 1)

    // Long replies: only the few that fill the view are laid out.
    let long = (0..<80).map { ChatMessage(role: .assistant, content: String(repeating: "A paragraph of a long reply.\n", count: 40) + "\($0)") }
    let newest = ChatViewport(), other = UUID()
    newest.show(other, order: long.map(\.id), model: store, rows: long)
    #expect(newest.range.upperBound == 80 && newest.range.count <= 2, "\(newest.range)")

    // A row near the end fills the view upwards too, and the page ends with the newest.
    let third = UUID(), end = ChatViewport()
    store.restore([third.uuidString: ids[78].uuidString])
    end.show(third, order: ids, model: store, rows: short)
    #expect(end.range == (80 - ChatViewport.pageSize)..<80 && !end.hasLater)

    // Rows shorter than estimated: the page grows below the row at the top, which does not move.
    func measure(_ viewport: ChatViewport, height: CGFloat) {
        let frames = Dictionary(uniqueKeysWithValues: viewport.range.map { index in
            (ids[index], CGRect(x: 0, y: CGFloat(index - 37) * height, width: 400, height: height))
        })
        viewport.measured(ChatVisibleRows(rows: frames, start: 0, bottom: 0, height: 600))
    }
    let few = (0..<80).map { ChatMessage(role: .assistant, content: String(repeating: "x\n", count: 30) + "\($0)") }
    let grows = ChatViewport(), fourth = UUID()
    store.restore([fourth.uuidString: few[37].id.uuidString])
    grows.show(fourth, order: few.map(\.id), model: store, rows: few)
    let opened = grows.range
    #expect(opened.lowerBound == 37 && opened.count < ChatViewport.pageSize)
    let frames = Dictionary(uniqueKeysWithValues: grows.range.map { (few[$0].id, CGRect(x: 0, y: CGFloat($0 - 37) * 20, width: 400, height: 20)) })
    grows.measured(ChatVisibleRows(rows: frames, start: 0, bottom: 0, height: 600))
    #expect(grows.range.lowerBound == 37 && grows.range.count > opened.count)
    _ = measure
}

@MainActor @Test func aChatWithUnreadRepliesOpensAtTheEarliestOfThem() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    var rows: [ChatMessage] = []
    for n in 0..<10_000 { rows.append(ChatMessage(role: n.isMultiple(of: 2) ? .user : .assistant, content: "row \(n)")) }
    // A silent reply is never counted unread, nor is the user's own message.
    rows.append(ChatMessage(role: .assistant, content: "[SILENT]"))
    let bot = Bot(name: "Long", backend: .mock, messages: rows), other = Bot(name: "Other", backend: .mock)
    store.bots = [other, bot]
    store.open(other, remember: false)
    store.chatScroll.saw(bot.id, top: rows[100].id, atBottom: false)
    bot.unreadCount = 2_500
    store.open(bot, remember: false)
    #expect(bot.unreadCount == 0)
    let order = rows.filter { !$0.isSilent }.map(\.id)
    let viewport = ChatViewport()
    viewport.show(bot.id, order: order, model: store.chatScroll)
    let anchor = 10_000 - 2 * 2_500 + 1
    #expect(viewport.destination == .row(rows[anchor].id, .top), "unread wins over the saved position")
    #expect(viewport.range.contains(anchor) && viewport.range.count <= ChatViewport.pageSize, "one page is mounted, not the transcript")
    #expect(viewport.range.lowerBound == anchor, "the page starts with the row shown at the top")

    // Opened once: the next time it opens where it was left.
    store.open(other, remember: false)
    store.open(bot, remember: false)
    let again = ChatViewport()
    again.show(bot.id, order: order, model: store.chatScroll)
    #expect(again.destination == .row(rows[100].id, .top))

    // Nothing unread and nothing saved: the newest.
    store.chatScroll.toBottom(bot.id)
    store.open(other, remember: false)
    store.open(bot, remember: false)
    let newest = ChatViewport()
    newest.show(bot.id, order: order, model: store.chatScroll)
    #expect(newest.destination == .latest && !newest.hasLater)

    // Selecting the chat that is already on screen leaves it where it is.
    bot.unreadCount = 1
    store.open(bot, remember: false)
    #expect(store.chatScroll.takeUnreadOpening(bot.id) == nil)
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

@MainActor @Test func openingFromTheAttentionViewOpensTheSelectedChatAtItsUnread() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let reply = ChatMessage(role: .assistant, content: "new")
    let bot = Bot(name: "B", backend: .mock, messages: [ChatMessage(role: .user, content: "q"), reply, ChatMessage(role: .assistant, content: "newer")])
    let group = GroupChat(name: "G", memberIDs: [bot.id])
    group.messages = [ChatMessage(role: .assistant, content: "g1"), ChatMessage(role: .assistant, content: "g2")]
    store.bots = [bot]; store.groups = [group]
    store.open(bot, remember: false)
    store.showOnlyAttention = true
    bot.unreadCount = 2
    store.open(bot, remember: false)
    #expect(store.chatScroll.takeUnreadOpening(bot.id)?.id == reply.id, "the chat was off screen behind the attention view")
    store.open(group, remember: false)
    store.showOnlyAttention = true
    group.unreadCount = 2
    store.open(group, remember: false)
    #expect(store.chatScroll.takeUnreadOpening(group.id)?.id == group.messages[0].id)
}

@MainActor @Test func anUnreadReplyThatIsNotShownOpensAtTheNearestEarlierRow() {
    let rows = (0..<10).map { ChatMessage(role: .assistant, content: "row \($0)", createdAt: Date(timeIntervalSince1970: Double($0) * 10)) }
    let hidden = ChatMessage(role: .assistant, content: "gone", createdAt: Date(timeIntervalSince1970: 55))
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    model.opensUnread(chat, at: .init(hidden))
    viewport.show(chat, order: rows.map(\.id), model: model, rows: rows)
    #expect(viewport.destination == .row(rows[5].id, .top))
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
    func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) { if (id as? String) == ChatScrollAnchor.bottom { toBottom += 1 } }
}

@MainActor private func settledAtTheNewest(_ count: Int = 40) async -> (ChatViewport, ChatScrollModel, RecordingScroller, UUID, [UUID]) {
    let model = ChatScrollModel(), chat = UUID(), viewport = ChatViewport(), scroller = RecordingScroller()
    let ids = (0..<count).map { _ in UUID() }
    viewport.show(chat, order: ids, model: model)
    viewport.attach(scroller)
    await viewport.position(proxy: scroller)
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -1000, bottom: 600, height: 600))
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
    let (viewport, model, _, chat, ids) = await settledAtTheNewest()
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
    viewport.measured(ChatVisibleRows(rows: [ids[30]: CGRect(x: 0, y: 100, width: 400, height: 80)], start: -700, bottom: 900, height: 600))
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
