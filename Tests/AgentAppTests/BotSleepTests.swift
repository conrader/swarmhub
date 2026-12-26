import AppKit
import SwiftUI
import Testing
@testable import AgentApp

func sleepMember(_ id: String, sleeping: Bool? = nil) -> [String: Any] {
    var row: [String: Any] = ["id": id, "name": "Owner", "agent_name": "owner", "template": "", "model": "",
                              "instructions": "", "projects": [Int](), "main": false, "takes_messages": false,
                              "takes_initiative": true, "notifications": true]
    row["sleeping"] = sleeping
    return row
}

@Test func sleepingDecodesOlderTeamMembers() throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    for value in [nil, false, true] as [Bool?] {
        let data = try JSONSerialization.data(withJSONObject: sleepMember("owner", sleeping: value))
        let bot = try decoder.decode(HerdrClient.TeamMember.self, from: data)
        #expect(bot.sleeping == (value ?? false))
    }
}

@MainActor func sleepFixture(_ handler: @escaping MockHTTPProtocol.Handler) -> (AppStore, HerdrServer, Bot) {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let http = MockHTTPProtocol.serve(handler)
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://" + http.host)
    store.saveHerdrServer(server, token: UUID().uuidString)
    store.herdrClientSetup = { $0.session = http.session }
    let bot = Bot(name: "Owner", backend: .herdr)
    store.bots = [bot]
    store.selectedBot = bot
    return (store, server, bot)
}

@Test @MainActor func sleepingRollsBackAndHoldsLocalGoalsAndWarmStarts() async throws {
    let posts = AwaitableLog<Data>()
    let (store, server, bot) = sleepFixture { request in
        if let data = request.bodyData { posts.append(data) }
        return (503, ["error": "Fixture unavailable"])
    }
    #expect(!store.supportsSleep(bot))
    store.applySleepingBots([], on: server)
    store.setHerdrTakesMessages(false, for: bot)
    store.setSleeping(true, for: bot)
    #expect(store.isSleeping(bot))
    try await waitUntil { store.sleepChanges.isEmpty }
    #expect(!store.isSleeping(bot) && store.errorMessage != nil)
    #expect(try JSONSerialization.jsonObject(with: #require(posts.all.first)) as? [String: Bool] == ["sleeping": true])
    #expect(!store.herdrTakesMessages(bot) && store.takesInitiative(bot))

    store.applySleepingBots([bot.id.uuidString.lowercased()], on: server)
    let goal = ChatGoal(objective: "Review", destination: store.goalDestination(for: bot))
    bot.goal = goal
    store.turns.scheduledGoals.insert(goal.id)
    store.dispatchQueuedGoals()
    #expect(bot.goal?.iteration == 0 && store.turns.scheduledGoals.contains(goal.id))
    #expect(store.warmHerdrAgent(for: bot) == nil)
    #expect(!store.anyTurnRunning)
}

@Test @MainActor func mountedSleepingChatWakesAndClearsSidebarIndicator() async throws {
    let writes = AwaitableLog<URLRequest>()
    let (store, server, bot) = sleepFixture { request in
        guard request.httpMethod == "POST", let id = request.url?.lastPathComponent,
              let data = request.bodyData, (try? JSONSerialization.jsonObject(with: data)) as? [String: Bool] == ["sleeping": false]
        else { return (404, [:]) }
        writes.append(request)
        return (200, ["bot": sleepMember(id, sleeping: false)])
    }
    store.setHerdrTakesMessages(false, for: bot)
    store.setHerdrKeepsReady(false, for: bot)
    store.applySleepingBots([bot.id.uuidString.lowercased()], on: server)
    let size = CGSize(width: 940, height: 500)
    _ = NSApplication.shared
    let content = HStack(spacing: 0) {
        BotRow(bot: bot, drafts: store.drafts, selected: true, botToDelete: .constant(nil)).frame(width: 210)
        ChatView(bot: bot)
    }.environmentObject(store).defaultAppStorage(store.defaults).frame(width: size.width, height: size.height)
        .environment(\.colorScheme, .light).background(Color.white)
    let host = NSHostingView(rootView: content)
    let window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }

    // The moon stands beside the name, so only the line with the name counts, without the bot.
    func rowGlyphInk() throws -> Int {
        let region = CGRect(x: 48, y: size.height / 2 - 19, width: 155, height: 17)
        let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: region))
        host.cacheDisplay(in: region, to: bitmap)
        var ink = 0
        for y in 0..<bitmap.pixelsHigh {
            for x in 0..<bitmap.pixelsWide {
                if let color = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.sRGB),
                   color.alphaComponent > 0.5 && max(color.redComponent, color.greenComponent, color.blueComponent) < 0.8 { ink += 1 }
            }
        }
        return ink
    }
    let before = try await mountedText(host)
    #expect(before.contains("Direct messages still work"))
    let sleepingInk = try rowGlyphInk()
    try clickMountedButton("Wake", in: host)
    try await waitUntil { !store.isSleeping(bot) }
    let after = try await mountedText(host)
    #expect(!after.contains("Direct messages still work"))
    #expect(try rowGlyphInk() < sleepingInk)
    #expect(writes.all.map { $0.url?.path } == ["/api/bots/" + bot.id.uuidString.lowercased()])
    #expect(!store.herdrTakesMessages(bot) && store.takesInitiative(bot))
}
