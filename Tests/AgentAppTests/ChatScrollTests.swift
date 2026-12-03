import Foundation
import Testing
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

@MainActor @Test func openingPageFitsActualRowsAroundSavedAnchor() {
    let ids = (0..<80).map { _ in UUID() }
    let store = ChatScrollModel(), chat = UUID(), viewport = ChatViewport()
    store.restore([chat.uuidString: ids[37].uuidString])
    viewport.show(chat, order: ids, model: store, fitOpeningPage: true)
    func measure(height: CGFloat) {
        let frames = Dictionary(uniqueKeysWithValues: viewport.range.map { index in
            (ids[index], CGRect(x: 0, y: CGFloat(index - 37) * height, width: 400, height: height))
        })
        viewport.measured(ChatVisibleRows(rows: frames, height: 600))
    }
    let first = viewport.range
    #expect(first.count < ChatViewport.pageSize && first.contains(37))
    measure(height: 40)
    let expanded = viewport.range
    #expect(expanded.count > first.count && expanded.contains(37))
    measure(height: 400)
    #expect(viewport.range == expanded && viewport.destination == .row(ids[37], .top))
    viewport.arrived(1)
    #expect(store.positions[chat] == ids[37] && store.away[chat] == 1)
    #expect(viewport.destination == .row(ids[37], .top))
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
