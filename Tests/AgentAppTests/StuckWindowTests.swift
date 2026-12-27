import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// When the window of these tests was first seen.
private let opened = Date(timeIntervalSince1970: 1_800_000_000)

/// Whether the scripted server still lists the window.
private final class StandingWindow: @unchecked Sendable {
    private let lock = NSLock()
    private var open = true
    var isOpen: Bool { lock.withLock { open } }
    func close() { lock.withLock { open = false } }
}

private func terminal(_ address: String, _ createdMs: UInt64) -> HerdrClient.AgentRef {
    HerdrClient.AgentRef(address: address, createdMs: createdMs)
}

/// The mark on the row of a bot that has stood at a window in its terminal for an hour, and the terminal it opens.
@MainActor @Suite(.serialized) struct StuckWindowTests {
    private func offline() -> ServerFixture {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        return fixture
    }

    private func window(_ bot: Bot, _ address: String = "t7", createdMs: UInt64 = 9) -> HerdrBlockedWindow {
        HerdrBlockedWindow(bot: bot.id.uuidString.lowercased(), sinceMs: Int64(opened.timeIntervalSince1970 * 1000),
                           terminal: terminal(address, createdMs))
    }

    @Test func theMarkComesAfterAnHourAndGoesWithTheWindow() {
        let fixture = offline(), store = fixture.store
        let bot = Bot(name: "Infra", backend: .herdr), other = Bot(name: "Legal", backend: .herdr)
        store.bots = [bot, other]
        // The row observes this box before anything is known.
        let box = store.herdrPolling.botBox(for: bot.id)

        store.now = { opened.addingTimeInterval(3_599) }
        store.applyBlockedWindows([window(bot)], on: fixture.server)
        #expect(store.stuckWindow(of: bot) == nil && box.stuckWindow == nil, "under an hour there is no mark")

        // The same reading, polled again when the hour is over.
        store.now = { opened.addingTimeInterval(3_600) }
        store.applyBlockedWindows([window(bot)], on: fixture.server)
        #expect(store.stuckWindow(of: bot)?.agent == terminal("t7", 9))
        #expect(store.stuckWindow(of: bot)?.since == opened && box.stuckWindow == store.stuckWindow(of: bot))
        #expect(store.stuckWindow(of: other) == nil)

        // Answered: the server lists it no longer.
        store.applyBlockedWindows([], on: fixture.server)
        #expect(store.stuckWindow(of: bot) == nil && box.stuckWindow == nil)

        // A server from before the list says nothing about windows.
        store.applyBlockedWindows([window(bot)], on: fixture.server)
        store.applyBlockedWindows(nil, on: fixture.server)
        #expect(store.stuckWindow(of: bot) == nil)
    }

    @Test func theMarkOpensTheTerminalTheWindowIsIn() {
        let fixture = offline(), store = fixture.store
        let bot = Bot(name: "Infra", backend: .herdr), other = Bot(name: "Legal", backend: .herdr)
        store.bots = [bot, other]
        store.now = { opened.addingTimeInterval(7_200) }
        store.applyBlockedWindows([window(bot, "box/t3", createdMs: 41), window(other, "t8", createdMs: 42)], on: fixture.server)

        store.openStuckWindow(of: other)
        #expect(store.decisionTerminal?.bot == other && store.decisionTerminal?.agent == terminal("t8", 42))
        store.openStuckWindow(of: bot)
        #expect(store.decisionTerminal?.bot == bot && store.decisionTerminal?.agent == terminal("box/t3", 41))

        // The terminal stays open for the person when the window has gone. A mark that has gone opens nothing.
        store.applyBlockedWindows([], on: fixture.server)
        #expect(store.decisionTerminal?.agent == terminal("box/t3", 41))
        store.decisionTerminal = nil
        store.openStuckWindow(of: bot)
        #expect(store.decisionTerminal == nil)
    }

    @Test func aBotOnAnotherServerDoesNotOpenATerminalOfTheOldOne() {
        let fixture = offline(), store = fixture.store
        let bot = Bot(name: "Infra", backend: .herdr)
        store.bots = [bot]
        store.now = { opened.addingTimeInterval(7_200) }
        store.applyBlockedWindows([window(bot)], on: fixture.server)
        #expect(store.stuckWindow(of: bot) != nil)

        let next = HerdrServer(id: "next", name: "Next", kind: .address, address: "http://next.example.com")
        store.saveHerdrServers([fixture.server, next])
        store.setHerdrServer(next.id, for: bot)
        #expect(store.stuckWindow(of: bot) == nil)
        store.openStuckWindow(of: bot)
        #expect(store.decisionTerminal == nil)
        // The old server's next reading does not speak for the bot any more.
        store.applyBlockedWindows([window(bot)], on: fixture.server)
        #expect(store.stuckWindow(of: bot) == nil)
    }

    @Test func thePolledFeedBringsAndClearsTheMark() async throws {
        let bot = Bot(name: "Infra", backend: .herdr), id = bot.id.uuidString.lowercased()
        let sinceMs = Int64(opened.timeIntervalSince1970 * 1000)
        let standing = StandingWindow()
        let fixture = ServerFixture { request in
            switch request.url?.path {
            case "/api/workspace": return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots": return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                let row: [String: Any] = ["bot": id, "since_ms": sinceMs, "terminal": ["address": "t7", "created_ms": 9]]
                let rows = standing.isOpen ? [row] : []
                return (200, ["items": [], "more": false, "blocked_windows": rows])
            default: return (404, [:])
            }
        }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.bots = [bot]
        store.now = { opened.addingTimeInterval(5_400) }

        await store.syncTeam(fixture.server)
        #expect(store.stuckWindow(of: bot)?.agent == terminal("t7", 9))
        standing.close()
        await store.syncTeam(fixture.server)
        #expect(store.stuckWindow(of: bot) == nil)
    }

    @Test func theRowSaysHowLongAndAClickOnlyOpensTheTerminal() async throws {
        let fixture = offline(), store = fixture.store
        let bot = Bot(name: "Infra", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = nil
        store.now = { opened.addingTimeInterval(8_100) }
        let row = SidebarBotSessions(bot: bot, groups: []) { inset in
            BotRow(bot: bot, drafts: store.drafts, selected: false, botToDelete: .constant(nil), headerInset: inset)
        }.environment(\.activityNow, opened.addingTimeInterval(8_100))
        try await withAccessibleBlock(row, fixture: fixture, size: .init(width: 264, height: 60)) { host in
            let mark = "sidebar.stuck_window.Infra"
            _ = try await mountedText(host)
            #expect(element(mark, in: host) == nil)

            store.applyBlockedWindows([window(bot)], on: fixture.server)
            try await waitUntil(timeout: .seconds(4)) { element(mark, in: host) != nil }
            let button = try #require(element(mark, in: host))
            let label: String? = button.accessibilityLabel?()
            #expect(label == StuckWindowMark.waits("Infra", since: opened, now: opened.addingTimeInterval(8_100)))
            #expect(button.accessibilityPerformPress?() == true)
            #expect(store.decisionTerminal?.agent == terminal("t7", 9))
            #expect(store.selectedBot == nil, "the row under the mark is not clicked")
            #expect(MockHTTPProtocol.recorded(fixture.host).allSatisfy { $0.httpMethod != "POST" }, "nothing is pressed in the terminal")

            store.applyBlockedWindows([], on: fixture.server)
            try await waitUntil(timeout: .seconds(4)) { element(mark, in: host) == nil }
        }
    }

    @Test func theWaitIsSaidInWords() {
        let english = Locale(identifier: "en_US")
        func words(_ seconds: TimeInterval) -> String { ListTime.words(opened, now: opened.addingTimeInterval(seconds), locale: english) }
        #expect(words(3_600) == "1 hour")
        #expect(words(8_100) == "2 hours, 15 minutes")
        #expect(words(90_000) == "1 day, 1 hour")
        #expect(L10n.tr("%@ has been waiting at a window in its terminal for %@.", "Infra", "1 hour", locale: "en")
            == "Infra has been waiting at a window in its terminal for 1 hour.")
    }

    @Test func theFeedDecodesItsWindowsAndAnOlderOneHasNone() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let page = try decoder.decode(HerdrClient.TeamPage.self, from: Data(
            #"{"items":[],"more":false,"blocked_windows":[{"bot":"a","since_ms":5000,"terminal":{"address":"t1","created_ms":42}}]}"#.utf8))
        #expect(page.blockedWindows == [HerdrBlockedWindow(bot: "a", sinceMs: 5_000, terminal: terminal("t1", 42))])
        let older = try decoder.decode(HerdrClient.TeamPage.self, from: Data(#"{"items":[],"more":false}"#.utf8))
        #expect(older.blockedWindows == nil)
    }
}
