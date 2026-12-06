import Foundation
import Testing
@testable import SwarmHub

/// Runs only against a real workspace server: `TEST_RUNNER_SWARMHUB_IT_ADDRESS` and `TEST_RUNNER_SWARMHUB_IT_TOKEN`
/// passed to `xcodebuild test`, and a bot named in `TEST_RUNNER_SWARMHUB_IT_BOT` whose agent answers.
@MainActor @Test(.enabled(if: ProcessInfo.processInfo.environment["SWARMHUB_IT_ADDRESS"] != nil))
func aRealServerListsBotsAndABotAnswersAMessage() async throws {
    let env = ProcessInfo.processInfo.environment
    let store = MobileStore(defaults: UserDefaults(suiteName: "it-\(UUID().uuidString)")!)
    let problem = await store.connect(address: env["SWARMHUB_IT_ADDRESS"]!, token: env["SWARMHUB_IT_TOKEN"]!)
    #expect(problem == nil, "\(problem ?? "")")
    defer { store.disconnect() }
    #expect(!store.bots.isEmpty)
    let bot = try #require(store.bots.first { $0.name == env["SWARMHUB_IT_BOT"] })
    let connection = store.connectionID
    await store.loadChat(bot, in: connection)
    let before = store.chats[bot.id]?.lines.filter { $0.role == .bot }.count ?? 0
    let note = "Phone check \(Int.random(in: 1000...9999))"
    await store.send(note, to: bot, in: connection)
    #expect(store.chats[bot.id]?.problem == nil, "\(store.chats[bot.id]?.problem ?? "")")
    var answered = false
    for _ in 0..<30 where !answered {
        try await Task.sleep(for: .seconds(1))
        await store.loadChat(bot, in: connection)
        let lines = store.chats[bot.id]?.lines ?? []
        answered = lines.contains { $0.role == .person && $0.text == note && !$0.pending } && lines.filter { $0.role == .bot }.count > before
    }
    #expect(answered, "the message and a new reply appear in the chat")
    #expect(store.missions.values.contains { $0.objective == "Keep the launch announcement plan current" } || env["SWARMHUB_IT_MISSION"] == nil)
}
