import AppKit
import Foundation
import Testing
@testable import AgentApp

/// A message shows at once, and what goes wrong with it shows on its own row, not in an alert.

@MainActor private func pastedImage(_ store: AppStore) throws -> ChatAttachment {
    let image = NSImage(size: CGSize(width: 40, height: 30), flipped: false) { rect in NSColor.orange.setFill(); rect.fill(); return true }
    let tiff = try #require(image.tiffRepresentation)
    let png = try #require(NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]))
    return try #require(store.prepareAttachment(imageData: png, name: "Pasted image.png"))
}

/// The composer used to read the server's workspace before an image message to an idle bot appeared (about five
/// seconds with no feedback). Now the bubble shows at once and the turn itself checks that the server takes files:
/// a server that cannot says so on the message's row, and no alert opens.
@Test @MainActor func anImageMessageShowsAtOnceAndAServerWithoutAttachmentsSaysSoOnItsRow() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.attachments = false
    let (store, bot) = try handoffStore(bridge)
    store.launchWorkEnabled = true
    let image = try pastedImage(store)

    #expect(store.send(text: "What is wrong here?", attachments: [image]))
    let user = try #require(bot.messages.first { $0.role == .user })
    #expect(user.attachments.map(\.id) == [image.id], "the bubble is in the chat when send returns")

    try await waitUntil { store.runningTurns.isEmpty }
    #expect(bridge.sent.isEmpty, "no file left the Mac")
    let reply = try #require(bot.messages.first { $0.role == .assistant })
    #expect(reply.turnState != .finished)
    #expect(bot.messages.contains { $0.role == .system && $0.content.contains("cannot receive attachments") })
    #expect(store.modalErrorMessage == nil)
}

/// A turn whose delivery fails leaves its row marked with the reason; the alert stays closed.
@Test @MainActor func aFailedDeliveryShowsOnTheRowNotInAnAlert() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.refusesLaunch = { _ in true }
    let (store, bot) = try handoffStore(bridge)
    store.launchWorkEnabled = true

    #expect(store.send(text: "Hello"))
    try await waitUntil { store.runningTurns.isEmpty }
    let reply = try #require(bot.messages.first { $0.role == .assistant })
    #expect(reply.turnState != .finished && reply.metadata[TurnKey.why] != nil)
    #expect(bot.messages.contains { $0.role == .system && $0.content.contains("The agent could not be started.") })
    #expect(store.modalErrorMessage == nil && store.errorMessage == nil)
    #expect(store.recentErrors.first?.reason == .send, "the failure is still in the recent errors list")
}

/// Every direct message to a bot on a chosen model reads the running agent first. A reading that another refresh
/// overtook (the chat header, a delivery callback) was dropped, and the message failed with "The running agent changed
/// while checking its model". The overtaken reading is still fresh for this message.
@Test @MainActor func aModelCheckOvertakenByAnotherRefreshStillDeliversTheMessage() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.modelAgent = "Codex"
    let (store, bot) = try handoffStore(bridge)
    bot.messages = [ChatMessage(role: .user, content: "Check the build"), ChatMessage(role: .assistant, content: "Build passed.")]
    store.setHerdrTemplate("tpl-one", for: bot)
    store.setHerdrModel("gpt-x", for: bot)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name, rows: [("task", "Check the build"), ("reply", "Build passed.")])
    let server = store.herdrServer(for: bot)
    let workspace = try await store.herdrClient(for: server).workspace()
    let agent = try #require(workspace.agents.first { $0.name == name })
    store.rememberModel(.init(server: server.id, core: "c", address: agent.address, created: agent.createdMs, id: "gpt-x", label: "GPT X"), for: bot)
    // Another refresh started later and finished first.
    store.herdrReadingUpdated[bot.id] = .now + .seconds(60)

    _ = try await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: workspace)
    #expect(!bridge.sent.contains { $0.route == "end" }, "the agent already runs the chosen model")
}

/// A reading that cannot be had at all (the server's model list failed, the reading raced a relaunch) does not stop
/// the message either: with no switch pending it goes to the running agent.
@Test @MainActor func aModelCheckWithNoReadingDeliversToTheRunningAgent() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.modelAgent = "Codex"
    let (store, bot) = try handoffStore(bridge)
    store.setHerdrTemplate("tpl-one", for: bot)
    store.setHerdrModel("gpt-x", for: bot)
    store.clearModelSwitch(bot.id) // the choice was applied long ago
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let server = store.herdrServer(for: bot)
    let workspace = try await store.herdrClient(for: server).workspace()
    // The agent is relaunched between the workspace this message read and the model check.
    #expect(try await store.restartHerdrAgent(for: bot))
    bridge.seed(agent: name)
    let ends = bridge.sent.filter { $0.route == "end" }.count

    _ = try await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: workspace)
    #expect(bridge.sent.filter { $0.route == "end" }.count == ends, "no switch was pending, so nothing is ended")
}

/// Every message to a bot on a chosen model read the agent afresh: the workspace, its profiles and the server's model
/// list (for Codex the server runs `codex-models`, seconds each time). When nothing is pending and the reading kept
/// for this same session already shows the chosen model, the message goes without that read.
@Test @MainActor func aSecondMessageToAnAgentAlreadyOnItsModelSkipsTheModelRead() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.modelAgent = "Codex"
    let (store, bot) = try handoffStore(bridge)
    store.setHerdrTemplate("tpl-one", for: bot)
    store.setHerdrModel("gpt-x", for: bot)
    store.clearModelSwitch(bot.id)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let server = store.herdrServer(for: bot)
    let first = try await store.herdrClient(for: server).workspace()
    let agent = try #require(first.agents.first { $0.name == name })
    store.rememberModel(.init(server: server.id, core: "c", address: agent.address, created: agent.createdMs, id: "gpt-x", label: "GPT X"), for: bot)

    _ = try await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: first)
    #expect(bridge.requests.contains { $0.hasPrefix("POST /api/runtime-models/") }, "the first message reads the agent")
    let before = bridge.requests.count
    let second = try await store.herdrClient(for: server).workspace()
    let afterWorkspace = bridge.requests.count
    #expect(afterWorkspace == before + 1)

    _ = try await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: second)
    let read = bridge.requests.dropFirst(afterWorkspace)
    #expect(read.isEmpty, "no second read: \(Array(read))")
    #expect(!bridge.sent.contains { $0.route == "end" })

    // A pending switch still reads the agent first.
    store.markModelSwitch(bot)
    let beforePending = bridge.requests.count
    _ = try? await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: second)
    #expect(bridge.requests.dropFirst(beforePending).contains { $0.hasPrefix("POST /api/runtime-models/") })
}

/// A pending model switch found the agent relaunched between the workspace the message read and the switch itself,
/// and the message failed with "Another session started…" / "The running agent changed while checking its model".
/// The agent really changed: the switch is tried once more on the new agent, and the message goes without an error.
@Test @MainActor func aPendingSwitchOnAnAgentThatChangedRetriesOnceWithTheNewAgent() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.modelAgent = "Codex"
    let (store, bot) = try handoffStore(bridge)
    store.setHerdrTemplate("tpl-one", for: bot)
    store.setHerdrModel("gpt-x", for: bot)
    store.markModelSwitch(bot)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let server = store.herdrServer(for: bot)
    let workspace = try await store.herdrClient(for: server).workspace()
    // Relaunched after this message read the workspace.
    #expect(try await store.restartHerdrAgent(for: bot))
    bridge.seed(agent: name)
    let ends = bridge.sent.filter { $0.route == "end" }.count

    _ = try await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: workspace)
    let ended = bridge.sent.filter { $0.route == "end" }.dropFirst(ends)
    #expect(ended.count == 1, "the new agent is switched to the chosen model")
    #expect(!bridge.liveNames.contains(name), "the new agent, not the old one, was ended for the switch")
    #expect(!store.modelSwitchPending(bot), "the switch went through")
}

/// An agent that changes again during the one retry: only then does the message say so.
@Test @MainActor func aSwitchOnAnAgentThatKeepsChangingSaysSoAfterOneRetry() async throws {
    let bridge = HandoffBridge()
    bridge.agentState = "idle"
    bridge.modelAgent = "Codex"
    let (store, bot) = try handoffStore(bridge)
    store.setHerdrTemplate("tpl-one", for: bot)
    store.setHerdrModel("gpt-x", for: bot)
    store.markModelSwitch(bot)
    let name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    bridge.seed(agent: name)
    let server = store.herdrServer(for: bot)
    let workspace = try await store.herdrClient(for: server).workspace()
    bridge.relaunchesOnWorkspaceRead = name

    do {
        _ = try await store.prepareDirectModel(bot: bot, server: server, template: "tpl-one", model: "gpt-x", in: workspace)
        Issue.record("an agent that keeps changing cannot be switched")
    } catch {
        #expect(error.localizedDescription == "The running agent changed while checking its model. Please retry the message.")
    }
    #expect(!bridge.sent.contains { $0.route == "end" }, "nothing is ended while the agent keeps changing")
    #expect(store.modelSwitchPending(bot), "the switch stays pending for the next message")
}
