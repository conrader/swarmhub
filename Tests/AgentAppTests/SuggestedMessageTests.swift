import Foundation
import Testing
@testable import AgentApp

// The suggested next message on the app side: when the server is asked, what it is told, and what is cached.

private let line = "Ship the Homebrew step next."

@MainActor private func suggestStore(_ bridge: HandoffBridge, rows: [ChatMessage]? = nil) throws -> (store: AppStore, bot: Bot) {
    bridge.suggestSentence = line
    let (store, bot) = try handoffStore(bridge)
    bot.messages = rows ?? [ChatMessage(role: .user, content: "status?"), ChatMessage(role: .assistant, content: "Signing works.")]
    return (store, bot)
}

private func settle() async { try? await Task.sleep(for: .milliseconds(300)) }

@Test func suggestAgainstAnOldServerIsNil() async throws {
    let bridge = HandoffBridge()
    bridge.suggestRoute = false
    #expect(try await bridge.client().suggest(bot: UUID(), lastID: UUID(), mission: nil, before: [], choice: nil) == nil)
}

@Test @MainActor func openingAChatAsksOnceAndShowsTheLine() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    store.refreshSuggestion(for: bot, opened: true)
    try await waitUntil { store.suggestion(for: bot) == line }
    store.refreshSuggestion(for: bot, opened: true)
    await settle()
    #expect(bridge.suggests.count == 1)
    let body = try #require(bridge.suggests.first)
    #expect(body["last_id"] as? String == bot.messages.last?.id.uuidString.lowercased())
    #expect((body["before"] as? [[String: String]])?.map { $0["role"] } == ["person", "bot"])
    #expect(body["mission"] == nil && body["choice"] == nil)
}

@Test @MainActor func aNewReplyAsksAgainAndTheOldLineGoesAway() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    store.refreshSuggestion(for: bot)
    try await waitUntil { store.suggestion(for: bot) == line }
    let reply = ChatMessage(role: .assistant, content: "Done.")
    bot.messages.append(reply)
    #expect(store.suggestion(for: bot) == nil)
    bridge.suggestSentence = "Update the readme."
    store.refreshSuggestion(for: bot)
    try await waitUntil { store.suggestion(for: bot) == "Update the readme." }
    #expect(bridge.suggests.count == 2)
    #expect(bridge.suggests[1]["last_id"] as? String == reply.id.uuidString.lowercased())
}

@Test @MainActor func nothingIsAskedWhileStreamingOrTyping() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    bot.messages.last?.isStreaming = true
    store.refreshSuggestion(for: bot)
    bot.messages.last?.isStreaming = false
    store.drafts.set("half a thought", for: bot.id)
    store.refreshSuggestion(for: bot)
    await settle()
    #expect(bridge.suggests.isEmpty)
}

@Test @MainActor func aGroupChatIsNotAsked() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    store.selectedGroup = GroupChat(name: "Team", memberIDs: [bot.id])
    store.refreshSuggestion(for: bot)
    await settle()
    #expect(bridge.suggests.isEmpty)
}

@Test @MainActor func aFailureLeavesNothingAndSaysNothing() async throws {
    let bridge = HandoffBridge()
    bridge.suggestStatus = 500
    let (store, bot) = try suggestStore(bridge)
    store.refreshSuggestion(for: bot)
    try await waitUntil { !bridge.suggests.isEmpty }
    await settle()
    #expect(store.suggestion(for: bot) == nil)
    #expect(bot.messages.allSatisfy { $0.role != .system })
    #expect(store.recentErrors.isEmpty)
}

@Test @MainActor func theBodyCarriesTheMissionAtMostSixLinesAndTheOpenChoice() async throws {
    let bridge = HandoffBridge()
    var rows: [ChatMessage] = (0..<5).flatMap { [ChatMessage(role: .user, content: "q\($0)"), ChatMessage(role: .assistant, content: "a\($0)")] }
    rows.append(ChatMessage(role: .assistant, content: "Which way?\n\n```choices\nWhich way?\n- Ship it\n- Wait\n```"))
    let (store, bot) = try suggestStore(bridge, rows: rows)
    store.herdrMissions[bot.id] = HerdrClient.ServerMission(
        id: 1, bot: bot.id.uuidString, objective: "Make the app known", state: "active", intervalSeconds: 3600, spentTodayUsd: 0,
        cycle: 1, nextMs: 0, running: false, stalls: 0, missed: 0, detail: "", nextStep: "")
    store.refreshSuggestion(for: bot)
    try await waitUntil { !bridge.suggests.isEmpty }
    let body = try #require(bridge.suggests.first)
    #expect(body["mission"] as? String == "Make the app known")
    #expect((body["before"] as? [Any])?.count == 6)
    #expect(body["choice"] as? [String] == ["Ship it", "Wait"])
}

@Test @MainActor func anEmptyAnswerIsNotAskedAgain() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    bridge.suggestSentence = nil
    store.refreshSuggestion(for: bot, opened: true)
    try await waitUntil { !bridge.suggests.isEmpty }
    await settle()
    store.refreshSuggestion(for: bot, opened: true)
    await settle()
    #expect(bridge.suggests.count == 1)
    #expect(store.suggestion(for: bot) == nil)
}

@Test @MainActor func aFinishedDirectTurnAsksOnceWithTheNewLastID() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    let (store, bot) = try suggestStore(bridge, rows: [])
    store.launchWorkEnabled = true
    store.burstQuiet = .zero
    #expect(store.send(text: "add the homebrew step"))
    try await waitUntil { store.runningTurns.isEmpty && !bridge.suggests.isEmpty }
    await settle()
    #expect(bridge.suggests.count == 1)
    #expect(bridge.suggests[0]["last_id"] as? String == bot.messages.last?.id.uuidString.lowercased())
    #expect(bot.messages.last?.role == .assistant)
}

@Test @MainActor func linesMissionAndChoicesAreCutToTheServersLimits() async throws {
    let bridge = HandoffBridge()
    let long = String(repeating: "é", count: 1500)
    let options = (0..<10).map { "\($0)" + String(repeating: "o", count: 400) }
    let card = "```choices\nPick\n" + options.map { "- " + $0 }.joined(separator: "\n") + "\n```"
    let (store, bot) = try suggestStore(bridge, rows: [ChatMessage(role: .user, content: long), ChatMessage(role: .assistant, content: card)])
    store.herdrMissions[bot.id] = HerdrClient.ServerMission(
        id: 1, bot: bot.id.uuidString, objective: String(repeating: "m", count: 2500), state: "active", intervalSeconds: 3600, spentTodayUsd: 0,
        cycle: 1, nextMs: 0, running: false, stalls: 0, missed: 0, detail: "", nextStep: "")
    store.refreshSuggestion(for: bot)
    try await waitUntil { !bridge.suggests.isEmpty }
    let body = try #require(bridge.suggests.first)
    #expect((body["mission"] as? String)?.unicodeScalars.count == 2000)
    #expect(((body["before"] as? [[String: String]])?.first?["text"])?.unicodeScalars.count == 1000)
    let choice = try #require(body["choice"] as? [String])
    #expect(choice.count == 8 && choice.allSatisfy { $0.unicodeScalars.count <= 300 })
}

@Test @MainActor func aTrailingSystemRowKeepsTheCachedSuggestion() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    store.refreshSuggestion(for: bot)
    try await waitUntil { store.suggestion(for: bot) == line }
    bot.messages.append(ChatMessage(role: .system, content: "warning"))
    #expect(store.suggestion(for: bot) == line)
    store.refreshSuggestion(for: bot)
    await settle()
    #expect(bridge.suggests.count == 1)
}

// The composer's ghost text: Tab takes the suggestion only into an empty composer with no menu open; Enter never does.

@Test func tabInsertsTheSuggestionIntoAnEmptyComposer() {
    #expect(ComposerSuggestion.tabInsertion(text: "", suggestion: line, menuOpen: false) == line)
    #expect(ComposerSuggestion.tabInsertion(text: "", suggestion: "  ", menuOpen: false) == nil)
    #expect(ComposerSuggestion.tabInsertion(text: "", suggestion: nil, menuOpen: false) == nil)
}

@Test func tabLeavesATypedDraftOrAnOpenMenuAlone() {
    #expect(ComposerSuggestion.tabInsertion(text: "hi", suggestion: line, menuOpen: false) == nil)
    #expect(ComposerSuggestion.tabInsertion(text: " ", suggestion: line, menuOpen: false) == nil)
    #expect(ComposerSuggestion.tabInsertion(text: "", suggestion: line, menuOpen: true) == nil)
}

@Test func theGhostTextShowsOnlyWhenEmptyAndIdle() {
    #expect(ComposerSuggestion.ghost(text: "", suggestion: line, streaming: false) == line)
    #expect(ComposerSuggestion.ghost(text: "a", suggestion: line, streaming: false) == nil)
    #expect(ComposerSuggestion.ghost(text: "", suggestion: line, streaming: true) == nil)
}

@Test @MainActor func anArrivingSuggestionTellsTheStoreToRedraw() async throws {
    let bridge = HandoffBridge()
    let (store, bot) = try suggestStore(bridge)
    var fired = 0
    let watch = store.objectWillChange.sink { fired += 1 }
    store.refreshSuggestion(for: bot)
    try await waitUntil { store.suggestion(for: bot) == line }
    #expect(fired > 0)
    watch.cancel()
}
