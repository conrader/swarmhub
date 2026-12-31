import AppKit
import Foundation
import Testing
@testable import AgentApp

@MainActor
struct UIStateConsistencyTests {
    private let baseTime = Date(timeIntervalSince1970: 1_750_000_000)

    private func makeStore(bots: [Bot]) -> AppStore {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.bots = bots
        return store
    }

    // MARK: 1. Ready vs active turn / undelivered queued user message (>15s)

    @Test func readyVsActiveTurnContradictionFiresAfter15s() throws {
        var auditor = UIStateConsistencyAuditor()
        let botID = UUID()
        let snapshot = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botID,
            botName: "Orion",
            uiStanding: .ready,
            serverHasActiveTurn: true,
            serverAgentState: "working"
        )

        #expect(auditor.evaluateStanding(snapshot, now: baseTime) == nil)
        #expect(auditor.evaluateStanding(snapshot, now: baseTime.addingTimeInterval(15)) == nil)

        let result = auditor.evaluateStanding(snapshot, now: baseTime.addingTimeInterval(15.5))
        let finding = try #require(result)
        #expect(finding.kind == .standingContradiction)
        #expect(finding.botID == botID)
        #expect(finding.botName == "Orion")
        #expect(finding.reason == "ready_while_server_active_turn")
        #expect(finding.elapsedSeconds >= 15.5)
        #expect(finding.details["ui_standing"] == "ready")
        #expect(finding.details["server_active_turn"] == "true")
        #expect(finding.details["server_agent_state"] == "working")
    }

    @Test func readyVsUndeliveredQueuedMessageOlderThan15sFires() throws {
        var auditor = UIStateConsistencyAuditor()
        let botID = UUID()
        let queuedAt = baseTime.addingTimeInterval(-10)
        let snapshot = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botID,
            botName: "Nova",
            uiStanding: .ready,
            serverHasActiveTurn: false,
            serverHasPendingMessage: true,
            oldestUndeliveredMessageAt: queuedAt,
            serverTaskState: "queued_behind_active_work"
        )

        // At baseTime, queued message is 10s old (<= 15s) -> no contradiction yet.
        #expect(auditor.evaluateStanding(snapshot, now: baseTime) == nil)
        // At +5s, queued message is exactly 15s old -> still within threshold.
        #expect(auditor.evaluateStanding(snapshot, now: baseTime.addingTimeInterval(5)) == nil)

        // At +6s, queued message is 16s old (> 15s) -> contradiction detected.
        let result = auditor.evaluateStanding(snapshot, now: baseTime.addingTimeInterval(6))
        let finding = try #require(result)
        #expect(finding.kind == .standingContradiction)
        #expect(finding.botID == botID)
        #expect(finding.reason == "ready_while_undelivered_message")
        #expect(finding.elapsedSeconds >= 16)
        #expect(finding.details["server_pending_message"] == "true")
        #expect(finding.details["server_task_state"] == "queued_behind_active_work")
        #expect(finding.details["undelivered_age_s"] == "16.0")
    }

    // MARK: 2. Working >30s vs idle server contradiction

    @Test func workingOver30sWhileServerIdleFiresWithoutTurnEndFalsePositives() throws {
        var auditor = UIStateConsistencyAuditor()
        let botID = UUID()
        // Even if the turn has been running for 2 minutes, contradiction duration starts when server goes idle.
        let snapshot = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botID,
            botName: "Atlas",
            uiStanding: .working,
            uiWorkingSince: baseTime.addingTimeInterval(-120),
            serverHasActiveTurn: false,
            serverHasPendingMessage: false,
            serverAgentState: "idle"
        )

        #expect(auditor.evaluateStanding(snapshot, now: baseTime) == nil)
        #expect(auditor.evaluateStanding(snapshot, now: baseTime.addingTimeInterval(30)) == nil)

        let result = auditor.evaluateStanding(snapshot, now: baseTime.addingTimeInterval(31))
        let finding = try #require(result)
        #expect(finding.kind == .standingContradiction)
        #expect(finding.botID == botID)
        #expect(finding.botName == "Atlas")
        #expect(finding.reason == "working_while_server_idle")
        #expect(finding.elapsedSeconds >= 31)
        #expect(finding.details["ui_standing"] == "working")
        #expect(finding.details["server_active_turn"] == "false")
        #expect(finding.details["server_pending_message"] == "false")
        #expect(finding.details["ui_working_for_s"] == "151.0")
    }

    // MARK: 3. Active-chat unread contradiction (>5s)

    @Test func activeForegroundChatUnreadBadgeFiresAfter5s() throws {
        var auditor = UIStateConsistencyAuditor()
        let botID = UUID()
        let snapshot = UIStateConsistencyAuditor.BotUnreadSnapshot(
            botID: botID,
            botName: "Jarvis",
            unreadCount: 3,
            isVisibleInActiveForegroundChat: true
        )

        #expect(auditor.evaluateUnread(snapshot, now: baseTime) == nil)
        #expect(auditor.evaluateUnread(snapshot, now: baseTime.addingTimeInterval(5)) == nil)

        let result = auditor.evaluateUnread(snapshot, now: baseTime.addingTimeInterval(5.5))
        let finding = try #require(result)
        #expect(finding.kind == .unreadContradiction)
        #expect(finding.botID == botID)
        #expect(finding.botName == "Jarvis")
        #expect(finding.reason == "unread_badge_while_active_foreground_chat")
        #expect(finding.elapsedSeconds >= 5.5)
        #expect(finding.details["unread_count"] == "3")
        #expect(finding.details["active_foreground_chat"] == "true")
    }

    @Test func storeForegroundUnreadAuditRecordsContradictionAfter5s() throws {
        let diagnostics = UIClickDiagnostics(fileURL: nil)
        let bot = Bot(name: "Vega", backend: .herdr)
        let store = makeStore(bots: [bot])
        store.open(bot, remember: false)
        // Simulate a stale unread badge arriving/persisting while Vega is the active foreground chat.
        bot.unreadCount = 2

        let initial = store.auditForegroundUnreadConsistency(now: baseTime, isAppInBackground: false, diagnostics: diagnostics)
        #expect(initial.isEmpty)

        let stillWithin = store.auditForegroundUnreadConsistency(now: baseTime.addingTimeInterval(4.5), isAppInBackground: false, diagnostics: diagnostics)
        #expect(stillWithin.isEmpty)

        let triggered = store.auditForegroundUnreadConsistency(now: baseTime.addingTimeInterval(6), isAppInBackground: false, diagnostics: diagnostics)
        #expect(triggered.count == 1)
        let entry = try #require(diagnostics.recent.last)
        #expect(entry.kind == "unread_contradiction")
        #expect(entry.fields["bot_id"] == bot.id.uuidString)
        #expect(entry.fields["bot_name"] == "Vega")
        #expect(entry.fields["unread_count"] == "2")
    }

    // MARK: 4. Browser Box >5s connecting hang (pure + live viewer timer)

    @Test func browserBoxConnectingHangFiresAfter5sAndIgnoresPausedViewer() throws {
        var auditor = UIStateConsistencyAuditor()
        let botID = UUID()

        let paused = UIStateConsistencyAuditor.BrowserBoxSnapshot(
            botID: botID,
            botName: "BrowserBot",
            serverID: "srv-1",
            transport: "h264",
            control: false,
            isConnecting: true,
            isPaused: true,
            connectingSince: baseTime.addingTimeInterval(-12),
            boxState: "running"
        )
        #expect(auditor.evaluateBrowserBox(paused, now: baseTime) == nil)

        let connecting = UIStateConsistencyAuditor.BrowserBoxSnapshot(
            botID: botID,
            botName: "BrowserBot",
            serverID: "srv-1",
            transport: "h264",
            control: false,
            isConnecting: true,
            isPaused: false,
            connectingSince: baseTime,
            boxState: "running"
        )
        #expect(auditor.evaluateBrowserBox(connecting, now: baseTime.addingTimeInterval(5)) == nil)

        let result = auditor.evaluateBrowserBox(connecting, now: baseTime.addingTimeInterval(5.5))
        let finding = try #require(result)
        #expect(finding.kind == .browserBoxConnectingHang)
        #expect(finding.botID == botID)
        #expect(finding.reason == "connecting_waiting_for_first_frame")
        #expect(finding.elapsedSeconds >= 5.5)
        #expect(finding.details["transport"] == "h264")
        #expect(finding.details["control"] == "false")
        #expect(finding.details["server_id"] == "srv-1")
        #expect(finding.details["box_state"] == "running")
    }

    @Test func liveBrowserBoxViewerEmitsConnectingHangDiagnosticWithoutBreakingLink() async throws {
        _ = NSApplication.shared
        let diagnostics = UIClickDiagnostics(fileURL: nil)
        diagnostics.consistencyAuditor = UIStateConsistencyAuditor(browserBoxConnectingThreshold: 0.06)

        let botID = UUID()
        let viewer = BrowserBoxViewer()
        viewer.evaluateJS = { _ in }
        viewer.diagnostics = diagnostics
        viewer.botID = botID
        viewer.serverID = "local"
        viewer.connectingHangThreshold = .milliseconds(60)
        viewer.vncOpenTimeout = .seconds(20)

        viewer.show(
            path: "/ws/vnc?ticket=test",
            control: false,
            connection: URL(string: "http://127.0.0.1:49152")!,
            transport: .vnc
        )
        #expect(viewer.link == .opening(control: false))

        var recorded: UIClickDiagnostics.Entry?
        for _ in 0..<40 {
            if let entry = diagnostics.recent.last(where: { $0.kind == "browser_box_connecting_hang" }) {
                recorded = entry
                break
            }
            try await Task.sleep(for: .milliseconds(15))
        }

        let hangEntry = try #require(recorded)
        #expect(hangEntry.fields["bot_id"] == botID.uuidString)
        #expect(hangEntry.fields["transport"] == "vnc")
        #expect(hangEntry.fields["reason"] == "connecting_waiting_for_first_frame")
        // Diagnostic timer must never mutate viewer link or break reconnect logic.
        #expect(viewer.link == .opening(control: false))
        viewer.disconnect()
    }

    @Test func liveBrowserBoxViewerConnectingBeforeThresholdProducesZeroContradictions() async throws {
        _ = NSApplication.shared
        let diagnostics = UIClickDiagnostics(fileURL: nil)
        diagnostics.consistencyAuditor = UIStateConsistencyAuditor(browserBoxConnectingThreshold: 0.25)

        var scripts: [String] = []
        let viewer = BrowserBoxViewer()
        viewer.evaluateJS = { scripts.append($0) }
        viewer.readPasteboard = { (nil, 0) }
        viewer.diagnostics = diagnostics
        viewer.botID = UUID()
        viewer.connectingHangThreshold = .milliseconds(250)

        viewer.show(
            path: "/ws/vnc?ticket=fast",
            control: false,
            connection: URL(string: "http://127.0.0.1:49152")!,
            transport: .vnc
        )
        viewer.received(["event": "ready"])
        let connectScript = try #require(scripts.last(where: { $0.contains("connect.apply") }))
        let attemptRange = try #require(connectScript.range(of: "[0-9A-F]{8}(-[0-9A-F]{4}){3}-[0-9A-F]{12}", options: .regularExpression))
        let attempt = String(connectScript[attemptRange])
        viewer.received(["event": "connect", "control": false, "attempt": attempt])
        #expect(viewer.link == .watching)

        try await Task.sleep(for: .milliseconds(320))
        #expect(diagnostics.recent.filter { $0.kind == "browser_box_connecting_hang" }.isEmpty)
        viewer.disconnect()
    }

    // MARK: 5. Clean consistent state produces 0 contradictions

    @Test func cleanConsistentStatesProduceZeroContradictions() {
        var auditor = UIStateConsistencyAuditor()
        let botA = UUID()
        let botB = UUID()
        let botC = UUID()
        let botD = UUID()

        let standings: [UIStateConsistencyAuditor.BotStandingSnapshot] = [
            // Ready & server idle
            .init(botID: botA, botName: "A", uiStanding: .ready, serverHasActiveTurn: false, serverHasPendingMessage: false),
            // Working & server active turn
            .init(botID: botB, botName: "B", uiStanding: .working, uiWorkingSince: baseTime.addingTimeInterval(-90), serverHasActiveTurn: true),
            // Queued & server has old undelivered message
            .init(botID: botC, botName: "C", uiStanding: .queued, serverHasPendingMessage: true, oldestUndeliveredMessageAt: baseTime.addingTimeInterval(-45)),
            // Working & server starting up (not idle)
            .init(botID: botD, botName: "D", uiStanding: .working, serverHasActiveTurn: false, serverHasPendingMessage: false, serverIsStartingOrBlocked: true)
        ]

        let unreads: [UIStateConsistencyAuditor.BotUnreadSnapshot] = [
            .init(botID: botA, botName: "A", unreadCount: 0, isVisibleInActiveForegroundChat: true),
            .init(botID: botB, botName: "B", unreadCount: 4, isVisibleInActiveForegroundChat: false)
        ]

        let boxWatching = UIStateConsistencyAuditor.BrowserBoxSnapshot(
            botID: botA,
            transport: "h264",
            isConnecting: false,
            connectingSince: nil,
            boxState: "running"
        )

        for offset in [0.0, 10.0, 25.0, 45.0, 120.0] {
            let t = baseTime.addingTimeInterval(offset)
            #expect(auditor.evaluateStandings(standings, now: t).isEmpty)
            #expect(auditor.evaluateUnreads(unreads, now: t).isEmpty)
            #expect(auditor.evaluateBrowserBox(boxWatching, now: t) == nil)
        }
    }

    // MARK: 6. Deduplication / 60s cooldown + recovery & recurrence

    @Test func deduplicationCooldownSuppressesWithin60sAndReEmitsAfterRecoveryAndRecurrence() throws {
        var auditor = UIStateConsistencyAuditor()
        let botA = UUID()
        let botB = UUID()

        let brokenA = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botA,
            botName: "Alpha",
            uiStanding: .ready,
            serverHasActiveTurn: true
        )
        let cleanA = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botA,
            botName: "Alpha",
            uiStanding: .ready,
            serverHasActiveTurn: false
        )
        let brokenB = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botB,
            botName: "Beta",
            uiStanding: .ready,
            serverHasActiveTurn: true
        )

        // First incident for botA: onset at t=0, fires at t=16.
        #expect(auditor.evaluateStanding(brokenA, now: baseTime) == nil)
        #expect(auditor.evaluateStanding(brokenB, now: baseTime) == nil)
        let firstAResult = auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(16))
        let firstA = try #require(firstAResult)
        #expect(firstA.kind == .standingContradiction)

        // Duplicate evaluations within 60s cooldown (t=20, t=45, t=75) are suppressed for botA.
        #expect(auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(20)) == nil)
        #expect(auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(45)) == nil)
        #expect(auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(75)) == nil)

        // Independent key (botB) is NOT suppressed by botA's cooldown.
        let firstBResult = auditor.evaluateStanding(brokenB, now: baseTime.addingTimeInterval(20))
        let firstB = try #require(firstBResult)
        #expect(firstB.botID == botB)

        // Once 60s cooldown elapses (16 + 60 = 76) while still broken, botA re-emits once and re-arms cooldown.
        let afterCooldownAResult = auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(76))
        let afterCooldownA = try #require(afterCooldownAResult)
        #expect(afterCooldownA.botID == botA)
        #expect(auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(90)) == nil)

        // Recovery at t=95 clears onset and cooldown for botA.
        #expect(auditor.evaluateStanding(cleanA, now: baseTime.addingTimeInterval(95)) == nil)

        // Recurrence starts at t=96: silent until >15s, then re-emits at t=112 even though <60s since t=76.
        #expect(auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(96)) == nil)
        #expect(auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(110)) == nil)
        let recurredAResult = auditor.evaluateStanding(brokenA, now: baseTime.addingTimeInterval(112))
        let recurredA = try #require(recurredAResult)
        #expect(recurredA.kind == .standingContradiction)
        #expect(recurredA.botID == botA)
    }

    // MARK: 7. Structured JSONL persistence through UIClickDiagnostics

    @Test func diagnosticsWritesStructuredJSONLEntriesForContradictions() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ui-consistency-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let logURL = dir.appendingPathComponent("ui-diagnostics.log")
        let diagnostics = UIClickDiagnostics(fileURL: logURL, maxFileBytes: 64 * 1024)
        let botID = UUID()

        let standing = UIStateConsistencyAuditor.BotStandingSnapshot(
            botID: botID,
            botName: "Orion",
            uiStanding: .ready,
            serverHasPendingMessage: true,
            oldestUndeliveredMessageAt: baseTime.addingTimeInterval(-25)
        )
        let unread = UIStateConsistencyAuditor.BotUnreadSnapshot(
            botID: botID,
            botName: "Orion",
            unreadCount: 1,
            isVisibleInActiveForegroundChat: true
        )
        let box = UIStateConsistencyAuditor.BrowserBoxSnapshot(
            botID: botID,
            botName: "Orion",
            serverID: "srv-main",
            transport: "vnc",
            control: true,
            isConnecting: true,
            connectingSince: baseTime.addingTimeInterval(-8),
            boxState: "running"
        )

        #expect(diagnostics.auditBotStanding(standing, now: baseTime) != nil)
        #expect(diagnostics.auditBotUnread(unread, now: baseTime) == nil)
        #expect(diagnostics.auditBotUnread(unread, now: baseTime.addingTimeInterval(6)) != nil)
        #expect(diagnostics.auditBrowserBox(box, now: baseTime) != nil)
        diagnostics.flush()

        let raw = try String(contentsOf: logURL, encoding: .utf8)
        let lines = raw.split(separator: "\n")
        #expect(lines.count == 3)

        let decoder = JSONDecoder()
        let entries = try lines.map { try decoder.decode(UIClickDiagnostics.Entry.self, from: Data($0.utf8)) }
        #expect(entries.map(\.kind) == [
            "standing_contradiction",
            "unread_contradiction",
            "browser_box_connecting_hang"
        ])
        #expect(entries[0].fields["bot_id"] == botID.uuidString)
        #expect(entries[0].fields["reason"] == "ready_while_undelivered_message")
        #expect(entries[1].fields["reason"] == "unread_badge_while_active_foreground_chat")
        #expect(entries[2].fields["reason"] == "connecting_waiting_for_first_frame")
        #expect(entries[2].fields["transport"] == "vnc")
    }
}
