import AppKit
import Foundation
import Testing
@testable import AgentApp

// One bot per server holds the Browser Box, and only the person chooses it (Settings → Servers → Browser bot). The
// holder wears a globe on its avatar; no avatar wears the terminal badge any more.

private func client(_ handler: @escaping MockHTTPProtocol.Handler) -> (HerdrClient, String) {
    let (host, session) = MockHTTPProtocol.serve(handler)
    return (HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "secret-token", session: session), host)
}

@MainActor private func twoBots() -> (AppStore, Bot, Bot) {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let jarvis = Bot(name: "Jarvis", backend: .herdr), apex = Bot(name: "Apex", backend: .herdr)
    jarvis.canManageBots = true
    store.bots = [jarvis, apex]
    return (store, jarvis, apex)
}

private func id(_ bot: Bot) -> String { bot.id.uuidString.lowercased() }

@Test @MainActor func theGlobeShowsOnlyOnTheHolder() {
    let (store, jarvis, apex) = twoBots()
    // Before the server answered: the main bot, the default holder.
    #expect(store.isBrowserBot(jarvis) && !store.isBrowserBot(apex))
    store.browserBoxBots[store.herdrServer(for: apex).id] = .bot(id(apex))
    #expect(store.isBrowserBot(apex) && !store.isBrowserBot(jarvis))
    #expect(store.browserBot(for: jarvis) === apex)
    // No main bot, or an older server that gives every bot a box: nobody wears the globe.
    store.browserBoxBots[store.herdrServer(for: apex).id] = .bot(nil)
    #expect(!store.isBrowserBot(apex) && !store.isBrowserBot(jarvis))
    store.browserBoxBots[store.herdrServer(for: apex).id] = .everyBot
    #expect(!store.isBrowserBot(apex) && !store.isBrowserBot(jarvis))
}

@Test func noAvatarWearsATerminalBadge() {
    // A running helper no longer marks the avatar; only the browser bot's globe is drawn in that corner.
    #expect(BotAvatar.cornerBadge(isBrowserBot: false, hasActiveCodingAgent: true) == nil)
    #expect(BotAvatar.cornerBadge(isBrowserBot: false, hasActiveCodingAgent: false) == nil)
    #expect(BotAvatar.cornerBadge(isBrowserBot: true, hasActiveCodingAgent: true) == .browser)
    #expect(BrowserBotBadge.symbol == "globe" && BrowserBotBadge.label == "Browser bot")
    let sources = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    for path in ["Sources/AgentApp/Avatars/BotAvatarView.swift", "Sources/AgentApp/Views/SidebarPinnedStrip.swift",
                 "Apps/iOS/SwarmHub/BotListView.swift"] {
        let text = (try? String(contentsOf: sources.appendingPathComponent(path), encoding: .utf8)) ?? ""
        #expect(!text.isEmpty && !text.contains("AvatarTerminalBadge") && !text.contains("showsCodingBadge"), "\(path)")
    }
}

@Test @MainActor func thePickerChangesTheHolderThroughThePersonRouteAfterAYes() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.url?.path == "/api/browser-box/bot", request.httpMethod == "POST" {
            let sent = (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]) ?? [:]
            return (200, ["enabled": true, "runtime": "docker", "rootless": true, "isolates": true, "install": NSNull(), "bot": sent["bot"] ?? NSNull()])
        }
        return (200, ["enabled": true, "runtime": "docker", "rootless": true, "isolates": true, "install": NSNull(), "bot": "jarvis-id"])
    }
    let model = BrowserBoxSwitch()
    model.client = { c }
    await model.load()
    #expect(model.status?.holder == .bot("jarvis-id"))
    // Choosing asks first; nothing is sent until the person says yes.
    model.propose(bot: "apex-id")
    #expect(model.proposedBrowserBot == "apex-id")
    #expect(!MockHTTPProtocol.recorded(host).contains { $0.httpMethod == "POST" })
    model.cancelBrowserBot()
    #expect(model.proposedBrowserBot == nil)
    model.propose(bot: "apex-id")
    let moved = await model.confirmBrowserBot()
    #expect(moved == BrowserBoxSwitch.Move(from: "jarvis-id", to: "apex-id"))
    #expect(model.status?.holder == .bot("apex-id") && model.proposedBrowserBot == nil)
    let post = try #require(MockHTTPProtocol.recorded(host).first { $0.httpMethod == "POST" })
    #expect(post.url?.path == "/api/browser-box/bot")
    #expect(post.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token")
    let body = try #require(post.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any])
    #expect(body["bot"] as? String == "apex-id")
}

@Test @MainActor func confirmingBrowserBotSucceedsEvenIfDialogDismissesBeforeTaskRuns() async throws {
    let (c, host) = client { request -> (Int, Any) in
        if request.url?.path == "/api/browser-box/bot", request.httpMethod == "POST" {
            let sent = (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]) ?? [:]
            return (200, ["enabled": true, "runtime": "docker", "rootless": true, "isolates": true, "install": NSNull(), "bot": sent["bot"] ?? NSNull()])
        }
        return (200, ["enabled": true, "runtime": "docker", "rootless": true, "isolates": true, "install": NSNull(), "bot": "jarvis-id"])
    }
    let model = BrowserBoxSwitch()
    model.client = { c }
    await model.load()
    #expect(model.status?.holder == .bot("jarvis-id"))
    model.propose(bot: "apex-id")
    let target = model.proposedBrowserBot
    // Simulate SwiftUI confirmationDialog firing isPresented.set(false) before the Button's Task runs.
    model.cancelBrowserBot()
    #expect(model.proposedBrowserBot == nil)
    let moved = await model.confirmBrowserBot(target)
    #expect(moved == BrowserBoxSwitch.Move(from: "jarvis-id", to: "apex-id"))
    #expect(model.status?.holder == .bot("apex-id"))
    #expect(model.problem == nil)
    #expect(model.note == "Browser bot updated.")
    #expect(!model.switchingBrowserBot && !model.busy)
    let post = try #require(MockHTTPProtocol.recorded(host).first { $0.httpMethod == "POST" })
    #expect(post.url?.path == "/api/browser-box/bot")
    let body = try #require(post.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any])
    #expect(body["bot"] as? String == "apex-id")
}

@Test func aBrowserBotIsSuggestedButNeverChosen() {
    let bots: [BrowserBoxSwitch.Candidate] = [
        .init(id: "jarvis", name: "Jarvis", mission: "Run the team"),
        .init(id: "apex", name: "Apex", mission: nil),
        .init(id: "surfer", name: "Surfer", mission: "Browser use: book flights and fill web forms"),
    ]
    #expect(BrowserBoxSwitch.suggestion(among: bots, holder: "jarvis") == "surfer")
    #expect(BrowserBoxSwitch.suggestion(among: bots, holder: "surfer") == nil)
    #expect(BrowserBoxSwitch.suggestion(among: [.init(id: "b", name: "Browser Bot", mission: nil)], holder: "jarvis") == "b")
    #expect(BrowserBoxSwitch.suggestion(among: Array(bots.prefix(2)), holder: "jarvis") == nil)
}

@Test @MainActor func everyOtherBotPointsToTheHolderInsteadOfBoxControls() {
    let (store, jarvis, apex) = twoBots()
    #expect(store.browserBoxSection(for: jarvis) == .controls)
    #expect(store.browserBoxSection(for: apex) == .elsewhere(jarvis.id))
    #expect(BrowserBoxSection.line(holder: "Jarvis") == "Browser: Jarvis has the Browser Box")
    #expect(BrowserBoxSection.goTo(holder: "Jarvis") == "Go to Jarvis")
    store.browserBoxBots[store.herdrServer(for: apex).id] = .bot(id(apex))
    #expect(store.browserBoxSection(for: apex) == .controls && store.browserBoxSection(for: jarvis) == .elsewhere(apex.id))
    store.browserBoxBots[store.herdrServer(for: apex).id] = .bot(nil)
    #expect(store.browserBoxSection(for: apex) == .nobody)
    #expect(store.browserBoxSection(for: jarvis) == .controls, "the main bot gets it, so it is set up there")
    let session = store.browserBoxSession(bot: jarvis.id, server: store.herdrServer(for: jarvis))
    store.dropBrowserBoxSessions()
    #expect(store.browserBoxSession(bot: jarvis.id, server: store.herdrServer(for: jarvis)) === session)
    // Go to: the holder's chat, its Desktop tab open.
    store.browserBoxBots[store.herdrServer(for: apex).id] = .bot(id(jarvis))
    store.selectedBot = apex
    store.goToBrowserBot(from: apex)
    #expect(store.selectedBot === jarvis && store.infoTab == .desktop && store.showInfo)
}

// The holder's screen connection lives in the store, not in the panel: switching to another bot and back keeps it.

@Test @MainActor func switchingBotsAndBackKeepsTheOneScreenConnection() async throws {
    _ = NSApplication.shared
    let (store, jarvis, apex) = twoBots()
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" { return (200, ["path": "/desktop/session/" + String(repeating: "a", count: 43)]) }
        return (200, ["state": "running"])
    }
    let tickets = { MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.count }
    let server = store.herdrServer(for: jarvis)
    let session = store.browserBoxSession(bot: jarvis.id, server: server)
    #expect(store.browserBoxSession(bot: jarvis.id, server: server) === session)
    session.client = { c }
    session.reachable = { _ in true }
    session.attach()
    await session.refresh()
    #expect(tickets() == 1 && session.viewer.link != .idle)
    // Apex's chat: the panel goes, the connection stays (paused while hidden).
    session.detach()
    #expect(session.hidden && session.viewer.link != .idle)
    store.selectedBot = apex
    store.selectedBot = jarvis
    let again = store.browserBoxSession(bot: jarvis.id, server: server)
    #expect(again === session)
    again.attach()
    await again.refresh()
    #expect(tickets() == 1 && !again.hidden)
    // Hidden for 10 minutes: closed, and the store lets the session (its web view) go. A shorter while keeps it.
    again.detach()
    let since = try #require(again.hiddenSince)
    #expect(!again.closeIfIdle(now: since.addingTimeInterval(9 * 60)) && again.viewer.link != .idle)
    #expect(again.closeIfIdle(now: since.addingTimeInterval(10 * 60)) && again.viewer.link == .idle)
    #expect(BrowserBoxModel.hiddenLimit == 10 * 60)
    #expect(store.browserBoxSessions.isEmpty)
    // Shown again after that: a new session connects by itself.
    let fresh = store.browserBoxSession(bot: jarvis.id, server: server)
    #expect(fresh !== again)
}

@Test @MainActor func aConnectionThatEndedWhileHiddenReconnectsWhenShownAgain() async throws {
    _ = NSApplication.shared
    let (store, jarvis, _) = twoBots()
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" { return (200, ["path": "/desktop/session/" + String(repeating: "a", count: 43)]) }
        return (200, ["state": "running"])
    }
    let tickets = { MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.count }
    let session = store.browserBoxSession(bot: jarvis.id, server: store.herdrServer(for: jarvis))
    session.client = { c }
    session.reachable = { _ in true }
    session.attach()
    await session.refresh()
    #expect(tickets() == 1)
    session.detach()
    // The box restarted, the Mac slept or the tunnel reopened: the screen ended while nobody looked.
    session.viewer.failed("The screen connection ended.")
    session.attach()
    await session.refresh()
    #expect(tickets() == 2)
}

@Test @MainActor func aPauseAsksBeforeThePageLoadedIsKept() {
    let viewer = BrowserBoxViewer()
    viewer.setPaused(true)
    #expect(viewer.paused)
    viewer.setPaused(false)
    #expect(!viewer.paused)
}

@Test @MainActor func theTabAndTheWindowPollTheBoxOnce() async throws {
    let (c, host) = client { _ -> (Int, Any) in (200, ["state": "stopped"]) }
    let model = BrowserBoxModel(bot: UUID())
    model.client = { c }
    model.pollInterval = .milliseconds(100)
    let tab = Task { await model.follow() }, window = Task { await model.follow() }
    try await Task.sleep(for: .milliseconds(450))
    tab.cancel(); window.cancel()
    _ = await (tab.value, window.value)
    // The box's reads only (each loop also reads the Chrome mode, `/api/browser-chrome`).
    let reads = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "GET" && $0.url?.path != "/api/browser-chrome" }.count
    // One loop reads about five times in 450 ms; two would read about ten.
    #expect(reads >= 2 && reads <= 6, "\(reads)")
}

@Test @MainActor func aWindowLeftOpenForAFormerHolderShowsOnlyWhereTheBrowserIs() {
    let (store, jarvis, apex) = twoBots()
    store.browserBoxBots[store.herdrServer(for: apex).id] = .bot(id(apex))
    #expect(store.browserBoxSection(for: jarvis) == .elsewhere(apex.id))
    #expect(BrowserBoxWindow.showsControls(for: jarvis.id, in: store) == false)
    #expect(BrowserBoxWindow.showsControls(for: apex.id, in: store))
}

@Test @MainActor func aNewHolderClosesTheOldHoldersSession() {
    let (store, jarvis, apex) = twoBots()
    let server = store.herdrServer(for: jarvis)
    let old = store.browserBoxSession(bot: jarvis.id, server: server)
    // The server names another holder: the old holder's connection closes.
    store.browserBoxBots[server.id] = .bot(id(apex))
    #expect(old.viewer.link == .idle)
    #expect(store.browserBoxSession(bot: jarvis.id, server: server) !== old)
}

@Test @MainActor func closingTheWindowLeavesTheScreenWithTheTab() {
    let screen = NSView(), window = NSView(), tab = NSView(), windowRoot = NSView()
    windowRoot.addSubview(window)
    BrowserBoxScreen.show(screen, in: window)
    #expect(screen.superview === window)
    // The window closes: the tab takes the screen, then the window's own view goes.
    BrowserBoxScreen.show(screen, in: tab)
    window.removeFromSuperview()
    #expect(screen.superview === tab)
}

@Test @MainActor func relaunchAndLostControlOnlyRequestExistingWatchTickets() async throws {
    _ = NSApplication.shared
    let bot = UUID()
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" {
            return (200, ["path": "/desktop/session/" + String(repeating: "a", count: 43)])
        }
        return (200, ["state": "running", "can_resume": true])
    }
    for _ in 0..<2 {
        let session = BrowserBoxModel(bot: bot)
        session.client = { c }
        session.reachable = { _ in true }
        session.attach()
        await session.refresh()
        session.viewer.readPasteboard = { (nil, 0) }
        session.viewer.received(["event": "connect", "control": true])
        session.viewer.received(["event": "disconnect"])
        await session.refresh()
        session.close()
        await session.refresh()
    }
    let tickets = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }
    #expect(tickets.count == 4)
    for ticket in tickets {
        let data = try #require(ticket.bodyData)
        #expect(try JSONDecoder().decode([String: Bool].self, from: data) == ["control": false, "existing_only": true])
    }
}

@Test @MainActor func sameLoopbackPortOnDifferentSSHHostsCannotReuseAViewer() {
    let (store, bot, _) = twoBots()
    var server = store.herdrServer(for: bot)
    server.kind = .ssh
    server.sshHost = "one.invalid"
    let original = store.browserBoxSession(bot: bot.id, server: server)
    server.sshHost = "two.invalid"
    #expect(store.browserBoxSession(bot: bot.id, server: server) !== original)
}

@Test @MainActor func switchDuringTakeoverDiscardsLateTicketAndReattachesAsWatcher() async throws {
    _ = NSApplication.shared
    let (c, host) = client { request -> (Int, Any) in
        if request.httpMethod == "POST" {
            return (200, MockHTTPProtocol.Delayed(after: .milliseconds(150), status: 200,
                body: ["path": "/desktop/session/" + String(repeating: "b", count: 43)]))
        }
        return (200, ["state": "running", "can_resume": true])
    }
    let model = BrowserBoxModel(bot: UUID())
    model.client = { c }
    model.reachable = { _ in true }
    model.attach()
    let takeover = Task { await model.open(control: true) }
    try await MockHTTPProtocol.log(host).wait { !$0.isEmpty }
    model.detach()
    #expect(model.viewer.openRequest == nil)
    model.attach()
    await model.refresh()
    await takeover.value
    #expect(model.viewer.link == .opening(control: false))
    let posts = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }
    #expect(posts.count == 2)
    let last = try #require(posts.last?.bodyData)
    #expect(try JSONDecoder().decode([String: Bool].self, from: last)["control"] == false)
    model.close()
}

@Test @MainActor func handbackImmediatelyClosesControllerEvenIfWatchFails() async throws {
    _ = NSApplication.shared
    let (c, _) = client { _ in (409, ["error": "offline"]) }
    let model = BrowserBoxModel(bot: UUID())
    model.client = { c }
    model.attach()
    var scripts: [String] = []
    model.viewer.evaluateJS = { scripts.append($0) }
    model.viewer.readPasteboard = { (nil, 0) }
    model.viewer.received(["event": "ready"])
    model.viewer.received(["event": "connect", "control": true])
    await model.open(control: false)
    #expect(scripts.contains { $0.contains("swarmBox.disconnect()") })
    #expect(model.viewer.link != .controlling)
    model.close()
}

@Test @MainActor func expandedBrowserBoxDropsStaleRequests() {
    let (store, bot, _) = twoBots()
    var server = store.herdrServer(for: bot)
    let original = BrowserBoxWindowRequest(server: server, bot: bot.id, botName: bot.name)
    store.expandBrowserBox(original)
    #expect(store.expandedBrowserBox != nil)

    server.kind = .ssh
    server.sshHost = "replacement.invalid"
    store.saveHerdrServers([server])
    store.dropBrowserBoxSessions()
    #expect(store.expandedBrowserBox == nil)

    let replacement = BrowserBoxWindowRequest(server: server, bot: bot.id, botName: bot.name)
    store.expandBrowserBox(replacement)
    #expect(store.expandedBrowserBox?.server == server)
    bot.canManageBots = false
    store.dropBrowserBoxSessions()
    #expect(store.expandedBrowserBox == nil)

    store.browserBoxBots[server.id] = .everyBot
    store.expandBrowserBox(replacement)
    #expect(store.expandedBrowserBox != nil)
    store.bots.removeAll()
    store.dropBrowserBoxSessions()
    #expect(store.expandedBrowserBox == nil)
}

@Test @MainActor func staleOverlayCallbacksPreserveANewerBrowserBoxOnTheSameServerID() {
    let (store, bot, other) = twoBots()
    var server = store.herdrServer(for: bot)
    store.browserBoxBots[server.id] = .everyBot
    let old = BrowserBoxWindowRequest(server: server, bot: bot.id, botName: bot.name)
    store.expandBrowserBox(old)

    server.kind = .ssh
    server.sshHost = "replacement.invalid"
    store.saveHerdrServers([server])
    let current = BrowserBoxWindowRequest(server: server, bot: bot.id, botName: bot.name)
    #expect(old == current) // Floating windows share identity across endpoint edits.
    store.toggleExpandedBrowserBox(current)
    #expect(store.expandedBrowserBox?.server == server)
    store.dismissInvalidBrowserBoxOverlay()
    store.collapseBrowserBox(ifShowing: old)
    store.toggleExpandedBrowserBox(old)
    #expect(store.expandedBrowserBox?.server == server)

    let next = BrowserBoxWindowRequest(server: server, bot: other.id, botName: other.name)
    store.expandBrowserBox(next)
    store.collapseBrowserBox(ifShowing: current)
    #expect(store.expandedBrowserBox?.bot == other.id)
    other.backend = .mock
    store.dismissInvalidBrowserBoxOverlay()
    #expect(store.expandedBrowserBox == nil)
    store.expandBrowserBox(next)
    #expect(store.expandedBrowserBox == nil)
}
