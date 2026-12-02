import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor private struct DecisionFixture {
    let url = temporaryStore()
    let store: AppStore
    let bot = Bot(name: "Builder", backend: .herdr)
    let start = Date(timeIntervalSinceReferenceDate: 700_000_000)

    init() {
        store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = [bot]
        advance(to: 0)
    }

    func advance(to seconds: TimeInterval) {
        let date = start.addingTimeInterval(seconds)
        store.now = { date }
    }

    func record(_ subject: String) {
        store.recordInboxDecision(for: bot, server: store.herdrServer(for: bot), subject: subject, outcome: "Allowed")
    }

    func savedFile() throws -> StoreFile { try StoreFile.decode(Data(contentsOf: url)) }
}

@Test @MainActor func recentReceiptRoundTripsUntilExpiry() throws {
    let fixture = DecisionFixture()
    fixture.record("First")
    let receipt = try #require(fixture.store.recentInboxDecisions.first)
    #expect(receipt.decidedAt == fixture.start)
    let saved = try #require(fixture.savedFile().recentInboxDecisions?.first)
    #expect(saved.id == receipt.id && saved.decidedAt == receipt.decidedAt)
    fixture.advance(to: 86_399)
    fixture.store.adoptStoreFile(try fixture.savedFile())
    #expect(fixture.store.recentInboxDecisions.map(\.id) == [receipt.id])
    #expect(fixture.store.storeFile.recentInboxDecisions?.first?.id == receipt.id)

    fixture.advance(to: 86_400)
    fixture.store.save()
    #expect(try fixture.savedFile().recentInboxDecisions == nil)
    fixture.record("Second")
    #expect(fixture.store.recentInboxDecisions.map(\.subject) == ["Second"])
    fixture.advance(to: 2 * 86_400 + 1)
    fixture.store.pruneExpiredInboxDecisions()
    #expect(fixture.store.recentInboxDecisions.isEmpty)
}

@Test @MainActor func adoptionDropsLegacyAndExpiredReceipts() throws {
    let fixture = DecisionFixture()
    fixture.record("Legacy")
    fixture.record("At cutoff")
    fixture.advance(to: 1)
    fixture.record("Still recent")
    var json = try #require(JSONSerialization.jsonObject(with: Data(contentsOf: fixture.url)) as? [String: Any])
    var rows = try #require(json["recentInboxDecisions"] as? [[String: Any]])
    let legacy = try #require(rows.firstIndex { $0["subject"] as? String == "Legacy" })
    rows[legacy].removeValue(forKey: "decidedAt")
    json["recentInboxDecisions"] = rows
    let file = try StoreFile.decode(JSONSerialization.data(withJSONObject: json))
    let decoded = try #require(file.recentInboxDecisions)
    #expect(decoded.map(\.subject) == ["Still recent", "At cutoff", "Legacy"])
    #expect(decoded[legacy].decidedAt == nil)

    fixture.advance(to: 86_400)
    fixture.store.adoptStoreFile(file)
    #expect(fixture.store.recentInboxDecisions.map(\.subject) == ["Still recent"])
    fixture.store.save()
    #expect(try fixture.savedFile().recentInboxDecisions?.map(\.subject) == ["Still recent"])
}

@Test @MainActor func clearReceiptsPreservesChatDecisionsOnDisk() throws {
    let fixture = DecisionFixture()
    let store = fixture.store
    let bot = fixture.bot
    let group = GroupChat(name: "Team", memberIDs: [bot.id])
    store.groups = [group]
    for chat in [nil, group] {
        store.recordCommandDecision(for: bot, server: store.herdrServer(for: bot), subject: "Review",
                                    outcome: "Denied", reviewer: nil, group: chat)
    }
    #expect(try fixture.savedFile().recentInboxDecisions?.count == 2)
    let direct = try #require(bot.messages.first)
    let shared = try #require(group.messages.first)
    store.clearRecentInboxDecisions()
    #expect(store.recentInboxDecisions.isEmpty)
    #expect(bot.messages.map(\.id) == [direct.id] && group.messages.map(\.id) == [shared.id])
    let saved = try fixture.savedFile()
    #expect(saved.recentInboxDecisions == nil)
    let savedBot = try #require(saved.bots.first)
    let savedGroup = try #require(saved.groups.first)
    #expect(savedBot.messages.map(\.id) == [direct.id] && savedGroup.messages.map(\.id) == [shared.id])
    #expect(savedBot.messages.map(\.content) == ["Denied · Review"])
    #expect(savedGroup.messages.map(\.content) == ["Builder · Denied · Review"])
    #expect((savedBot.messages + savedGroup.messages).allSatisfy { AppOnlyLine.isAppOnly($0) })
}

@Test @MainActor func mountedRecentDecisionsExpireAndClear() async throws {
    let fixture = DecisionFixture()
    fixture.record("Earlier decision")
    fixture.advance(to: 10)
    fixture.record("Later decision")
    fixture.advance(to: 86_399)

    _ = NSApplication.shared
    let frame = NSRect(x: 0, y: 0, width: 640, height: 480)
    let host = NSHostingView(rootView: WorkspaceActivityView(attentionOnly: true).environmentObject(fixture.store)
        .frame(width: frame.width, height: frame.height).environment(\.colorScheme, .light))
    let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }

    let initial = try await mountedText(host)
    #expect(initial.contains("Recent decisions") && initial.contains("Clear"))
    #expect(initial.contains("Earlier decision") && initial.contains("Later decision"))
    fixture.advance(to: 86_400)
    try await waitUntil(timeout: .seconds(10)) { fixture.store.recentInboxDecisions.count == 1 }
    let expired = try await mountedText(host)
    #expect(!expired.contains("Earlier decision") && expired.contains("Later decision"))
    try clickMountedButton("Clear", in: host)
    let cleared = try await mountedText(host)
    #expect(fixture.store.recentInboxDecisions.isEmpty)
    #expect(cleared.contains("No pending items") && !cleared.contains("Recent decisions") && !cleared.contains("Clear"))
}
