import AppKit
import Combine
import QuartzCore
import SwiftUI
import Testing
@preconcurrency import BotAvatarsKit
@testable import AgentApp

@MainActor @Suite(.serialized) struct BotSwitchBenchmarkTests {
    private static func makeHeavyFixtureStore() -> (store: AppStore, heavyBots: [Bot], destinations: [UUID: UUID]) {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.grokBotPresent = false
        let server = HerdrServer(id: "bench-ssh", name: "Studio", kind: .ssh, address: "http://127.0.0.1:8787", sshHost: "sb.tail9861ea.ts.net")
        store.saveHerdrServers([server])

        // Mirror Konrad's real MacBook store distribution (~32 bots, ~22k+ messages across heavy + normal bots).
        let counts: [Int] = [
            4500, 3800, 3200, 1400, 1200, 1100, 1000, 900,
            700, 700, 550, 500, 440, 310, 250, 180,
            140, 120, 120, 110, 75, 65, 60, 55,
            50, 48, 20, 10, 5, 0, 0, 0
        ]

        var bots: [Bot] = []
        var destinations: [UUID: UUID] = [:]
        let baseDate = Date(timeIntervalSince1970: 1_765_000_000)

        for (botIndex, msgCount) in counts.enumerated() {
            let bot = Bot(name: "Bot-\(botIndex)", backend: .herdr)
            bot.title = "Agent \(botIndex)"
            bot.botDescription = "Benchmark agent \(botIndex) handling workspace tasks."
            bot.persona = "Be concise, thorough, and verify every change."
            if botIndex == 0 { store.setCanManageBots(bot, true) }
            store.setHerdrServer(server.id, for: bot)

            var rows: [ChatMessage] = []
            rows.reserveCapacity(msgCount)
            var lastUserID: UUID?
            var lastQuestionID: UUID?

            for i in 0..<msgCount {
                let ts = baseDate.addingTimeInterval(Double(i) * 30)
                if i % 5 == 0 {
                    // Inter-bot exchange / system row (matching ~50% system/exchange share in real store.json)
                    let row = ChatMessage(
                        role: .system,
                        content: "Bot-\((botIndex + 1) % counts.count) asked Bot-\(botIndex) to verify build #\(i).",
                        createdAt: ts,
                        metadata: [
                            "herdrExchangeTitle": "Bot-\((botIndex + 1) % counts.count) → Bot-\(botIndex) · Ask",
                            "herdrExchangeFrom": "Bot-\((botIndex + 1) % counts.count)",
                            "herdrExchangeTo": bot.name,
                            "herdrExchangeKind": "ask",
                            "herdrExchangeState": "answered",
                            "herdrExchangeWakes": "true",
                            "herdrTeamEntry": "\(server.id):\(i)",
                            "herdrHistoryPlaced": String(ts.timeIntervalSince1970)
                        ]
                    )
                    rows.append(row)
                } else if i % 5 == 1 {
                    let hasAttachment = i > msgCount - 20 && i % 10 == 1
                    let attachments: [ChatAttachment] = hasAttachment
                        ? [ChatAttachment(id: UUID(), kind: .text, name: "report-\(i).md", mimeType: "text/markdown", byteCount: 1200, text: "# Report \(i)")]
                        : []
                    let meta: [String: String] = i % 25 == 1
                        ? [SteerKey.steer: "delivered", "herdrTeamEntry": "\(server.id):\(i)", "herdrHistoryPlaced": String(ts.timeIntervalSince1970)]
                        : (i == msgCount - 14 ? [SteerKey.steer: "failed"] : ["herdrTeamEntry": "\(server.id):\(i)", "herdrHistoryPlaced": String(ts.timeIntervalSince1970)])
                    let row = ChatMessage(
                        role: .user,
                        content: "Please check step \(i) in [module-\(i)](https://example.org/mod/\(i)) and verify the latency.",
                        createdAt: ts,
                        metadata: meta,
                        replyToID: i % 15 == 1 ? lastQuestionID : nil,
                        attachments: attachments
                    )
                    lastUserID = row.id
                    rows.append(row)
                } else {
                    let includeChoices = (i % 15 == 2)
                    let includeCode = (i % 3 == 0)
                    var text = """
                    ## Status Update \(i)
                    Completed check **#\(i)** across `Sources/AgentApp/Views` and verified https://example.org/build/\(i).

                    - Checked [transcript cache](https://example.org/cache/\(i))
                    - Verified `ChatViewport` range & scroll anchor
                    - Audited `InfoPanel` and `BotTodosPanel`
                    """
                    if includeCode {
                        text += """

                        | Metric | Value | Status |
                        | --- | --- | --- |
                        | Switch \(i) | \(i % 40) ms | OK |

                        ```swift
                        func checkItem_\(i)(_ count: Int) -> Int {
                            return count * 2 + \(i)
                        }
                        ```
                        """
                    }
                    if includeChoices {
                        text += """

                        ```choices
                        Should Bot-\(botIndex) proceed with step \(i)?
                        - Proceed
                        - Hold
                        ```
                        """
                    }
                    if botIndex == 0 && i == msgCount - 2 {
                        text += """

                        ```swarmhub
                        {"op":"create_bot","name":"QAHelper"}
                        ```
                        """
                    }
                    var meta: [String: String] = [
                        "herdrJournal": "\(server.id):\(i)",
                        "herdrTeamEntry": "\(server.id):\(i)",
                        "herdrHistoryPlaced": String(ts.timeIntervalSince1970)
                    ]
                    if let lastUserID { meta[TurnKey.forUser] = lastUserID.uuidString }
                    if includeChoices && i < msgCount - 80 {
                        meta["picked.1"] = "Proceed"
                    }
                    let row = ChatMessage(
                        role: .assistant,
                        content: text,
                        createdAt: ts,
                        metadata: meta,
                        replyToID: i % 10 == 2 ? lastUserID : nil,
                        turnState: .finished
                    )
                    if i % 6 == 2 {
                        var activity = ToolActivity()
                        for s in 0..<8 {
                            activity.steps.append(ToolStep(
                                name: s.isMultiple(of: 2) ? "read_file" : "run_command",
                                preview: "Sources/AgentApp/File\(s).swift",
                                startedAt: ts,
                                finishedAt: ts.addingTimeInterval(0.4),
                                failed: false,
                                callID: "call-\(i)-\(s)",
                                textOffset: s == 0 ? 0 : nil
                            ))
                        }
                        activity.total = 8
                        activity.endedAt = ts.addingTimeInterval(3.2)
                        row.activity = activity
                    }
                    if includeChoices { lastQuestionID = row.id }
                    rows.append(row)
                }
            }

            if let last = rows.last {
                destinations[bot.id] = last.id
            }
            bot.messages = rows
            bots.append(bot)
        }

        store.bots = bots

        // Populate realistic Fleet Todos & Helpers on the server so InfoPanel + Sidebar + Composer stay busy.
        let todos: [FleetBotTodo] = bots.prefix(12).enumerated().flatMap { idx, bot in
            let bID = bot.id.uuidString.lowercased()
            return [
                FleetBotTodo(id: idx * 10 + 1, botID: bID, botName: bot.name, title: "Investigate switch lag", status: "in_progress", source: "bot", createdMs: 1_765_000_000_000, updatedMs: 1_765_000_100_000),
                FleetBotTodo(id: idx * 10 + 2, botID: bID, botName: bot.name, title: "Verify benchmark p95", status: "queued", source: "user", eta: "10m", createdMs: 1_765_000_050_000, updatedMs: 1_765_000_050_000),
                FleetBotTodo(id: idx * 10 + 3, botID: bID, botName: bot.name, title: "Prior audit pass", status: "done", source: "helper", createdMs: 1_764_900_000_000, updatedMs: 1_764_950_000_000, completedMs: 1_764_950_000_000),
            ]
        }
        store.fleetTodosByServer[server.id] = FleetTodosResponse(
            generatedMs: 1_765_000_200_000,
            promises: [FleetPromiseTodo(id: 1, botID: bots[0].id.uuidString.lowercased(), botName: bots[0].name, text: "Send benchmark report", dueMs: 1_765_086_400_000, createdMs: 1_765_000_000_000, overdue: false)],
            handoffs: [],
            goals: [FleetGoalTodo(id: 1, botID: bots[1].id.uuidString.lowercased(), botName: bots[1].name, objective: "Keep UI <30ms", state: "running", pause: nil, detail: "Profiling", updatedMs: 1_765_000_100_000)],
            checkins: [],
            liveChecklists: [FleetLiveChecklist(botID: bots[0].id.uuidString.lowercased(), botName: bots[0].name, launchKey: "chk-0", steps: [
                HerdrTodoStep(title: "Profile MainActor", status: "done"),
                HerdrTodoStep(title: "Eliminate O(N) scans", status: "in_progress"),
                HerdrTodoStep(title: "Verify latency", status: "pending")
            ])],
            todos: todos
        )
        for bot in bots.prefix(6) {
            store.liveSteps[bot.id] = [
                HerdrTodoStep(title: "Step 1", status: "done"),
                HerdrTodoStep(title: "Step 2", status: "in_progress")
            ]
            store.herdrAgentPresence[bot.id] = HerdrAgentPresence(
                server: server,
                agent: HerdrClient.Agent(
                    address: "127.0.0.1:9001",
                    name: bot.herdrAgentName,
                    state: "ready",
                    createdMs: 1_765_000_000_000,
                    template: "claude",
                    status: nil,
                    sessionUsage: HerdrClient.SessionUsage(contextTokens: 32_000, windowTokens: 100_000, totalTokens: 15_400, opencodeCostUsd: 0.14)
                ),
                program: "Claude"
            )
        }

        return (store, Array(bots.prefix(5)), destinations)
    }

    private static func percentile(_ sorted: [Double], _ p: Double) -> Double {
        guard !sorted.isEmpty else { return 0 }
        let idx = min(sorted.count - 1, max(0, Int(ceil(Double(sorted.count) * p)) - 1))
        return sorted[idx]
    }

    private final class CountingHostingView: NSHostingView<AnyView> {
        var layoutCount = 0
        override func layout() {
            layoutCount &+= 1
            super.layout()
        }
    }

    private static func mountContentWindow(for store: AppStore) -> (host: CountingHostingView, window: NSWindow) {
        _ = NSApplication.shared
        let size = CGSize(width: 1280, height: 760)
        let host = CountingHostingView(
            rootView: AnyView(
                ContentView()
                    .environmentObject(store)
                    .defaultAppStorage(store.defaults)
                    .frame(width: size.width, height: size.height)
            )
        )
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        window.displayIfNeeded()
        host.layoutSubtreeIfNeeded()
        CATransaction.flush()
        return (host, window)
    }

    private static func avatarContainerViews(in view: NSView) -> [NSView] {
        var found: [NSView] = []
        if String(describing: type(of: view)) == "BotAvatarNSView" {
            found.append(view)
        }
        for child in view.subviews {
            found.append(contentsOf: avatarContainerViews(in: child))
        }
        return found
    }

    private static func displayDirtySubtree(_ view: NSView) {
        if view.needsDisplay {
            view.displayIfNeeded()
        }
        view.layer?.displayIfNeeded()
        for child in view.subviews {
            displayDirtySubtree(child)
        }
    }

    private static func ready(_ view: NSView, row: UUID) -> Bool {
        if let text = view as? TranscriptTextView,
           text.row == .message(row),
           !text.visibleRect.intersection(text.bounds).isEmpty {
            return true
        }
        return view.subviews.contains { ready($0, row: row) }
    }

    private static func scrollViews(in view: NSView) -> [NSScrollView] {
        var found: [NSScrollView] = []
        if let sv = view as? NSScrollView { found.append(sv) }
        for child in view.subviews { found.append(contentsOf: scrollViews(in: child)) }
        return found
    }

    @Test func heavyFleetBotSwitchLatencyMeetsBudget() async throws {
        let (store, heavyBots, destinations) = Self.makeHeavyFixtureStore()
        try #require(store.bots.count == 32)
        store.showInfo = true
        store.infoTab = .overview

        let starter = store.bots[10]
        store.open(starter, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        func switchAndMeasure(to bot: Bot) async throws -> (syncFrameMs: Double, totalVisibleMs: Double) {
            let targetRow = try #require(destinations[bot.id])
            let start = CACurrentMediaTime()
            store.openAndFocusComposer(.bot(bot))
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            let syncFrameMs = (CACurrentMediaTime() - start) * 1000

            let deadline = ContinuousClock.now.advanced(by: .seconds(15))
            while !Self.ready(host, row: targetRow) {
                try #require(ContinuousClock.now < deadline, "Timed out waiting for bot \(bot.name) destination row \(targetRow)")
                try await Task.sleep(for: .milliseconds(1))
                window.displayIfNeeded()
                host.layoutSubtreeIfNeeded()
                CATransaction.flush()
            }
            let totalVisibleMs = (CACurrentMediaTime() - start) * 1000
            return (syncFrameMs, totalVisibleMs)
        }

        // Prime starter chat once.
        _ = try await switchAndMeasure(to: starter)

        // 1. Cold switches into the 5 heaviest bots (4,500 down to 1,200 messages).
        var coldTotals: [Double] = []
        var coldSyncs: [Double] = []
        for bot in heavyBots {
            let m = try await switchAndMeasure(to: bot)
            coldSyncs.append(m.syncFrameMs)
            coldTotals.append(m.totalVisibleMs)
            try await Task.sleep(for: .milliseconds(50))
        }

        // 2. Warm switches alternating between the heaviest bots (both Overview and Todos inspector tabs).
        var warmTotals: [Double] = []
        var warmSyncs: [Double] = []
        for i in 0..<16 {
            if i == 8 { store.infoTab = .todos }
            let bot = heavyBots[i % 4]
            let m = try await switchAndMeasure(to: bot)
            warmSyncs.append(m.syncFrameMs)
            warmTotals.append(m.totalVisibleMs)
            try await Task.sleep(for: .milliseconds(30))
        }

        let coldSorted = coldTotals.sorted()
        let warmSorted = warmTotals.sorted()
        let warmSyncSorted = warmSyncs.sorted()
        let coldP50 = Self.percentile(coldSorted, 0.50)
        let coldMax = coldSorted.last ?? 0
        let warmP50 = Self.percentile(warmSorted, 0.50)
        let warmP95 = Self.percentile(warmSorted, 0.95)
        let warmMax = warmSorted.last ?? 0
        let syncP50 = Self.percentile(warmSyncSorted, 0.50)
        let syncMax = warmSyncSorted.last ?? 0

        print(String(format: "BotSwitchBenchmark cold(n=%d): p50=%.2fms max=%.2fms | warm(n=%d): p50=%.2fms p95=%.2fms max=%.2fms | syncFrame: p50=%.2fms max=%.2fms",
                     coldSorted.count, coldP50, coldMax,
                     warmSorted.count, warmP50, warmP95, warmMax,
                     syncP50, syncMax))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            #expect(warmP50 < 40.0, "Warm bot switch p50 \(warmP50)ms exceeded 40ms budget")
            #expect(warmP95 < 130.0, "Warm bot switch p95 \(warmP95)ms exceeded 130ms budget")
            #expect(warmMax < 130.0, "Warm bot switch max \(warmMax)ms exceeded 130ms budget")
            #expect(coldP50 < 200.0, "Cold bot switch p50 \(coldP50)ms exceeded 200ms budget")
            #expect(coldMax < 350.0, "Cold bot switch max \(coldMax)ms exceeded 350ms budget")
        }
    }

    private static func seedActiveHelpers(in store: AppStore, bots: [Bot]) {
        for bot in bots {
            let serverID = store.herdrServer(for: bot).id
            let helper = HerdrClient.Helper(
                address: "127.0.0.1:9100",
                createdMs: 1_765_000_000_000,
                name: "helper-\(bot.name)",
                template: "claude",
                task: "Active task",
                state: "live"
            )
            let helpers = HerdrClient.Helpers(
                core: "core-1",
                parent: HerdrClient.AgentRef(address: "127.0.0.1:9001", createdMs: 1_765_000_000_000),
                helpers: [helper]
            )
            store.herdrLive(.helpers(helpers), botID: bot.id, server: serverID)
        }
    }

    @Test func sidebarScrollAndLayoutLatencyMeetsBudget() async throws {
        let (store, heavyBots, _) = Self.makeHeavyFixtureStore()
        Self.seedActiveHelpers(in: store, bots: Array(heavyBots.prefix(4)))
        for bot in heavyBots.prefix(3) {
            store.beginTurn(in: bot, bot: bot, assistant: bot.messages.last)
        }
        store.showInfo = true
        store.open(store.bots[0], remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        _ = store.attentionCache.snapshot([:])
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()

        let sidebarScroll = try #require(
            Self.scrollViews(in: host).first { sv in
                sv.bounds.width > 150 && sv.bounds.width <= SidebarMetrics.width.max + 40
                    && (sv.documentView?.frame.height ?? 0) > sv.contentView.bounds.height
            },
            "Expected scrollable sidebar NSScrollView across 32-bot fleet"
        )
        let docHeight = try #require(sidebarScroll.documentView?.frame.height)
        let clipHeight = sidebarScroll.contentView.bounds.height
        let maxY = max(0, docHeight - clipHeight)

        ChatScrollProfiler.reset()
        var scrollFrameMs: [Double] = []
        for step in 0..<20 {
            let fraction = CGFloat(step % 10) / 9.0
            let y = maxY * fraction
            let t0 = CACurrentMediaTime()
            BotAvatarClock.shared.advanceFrameForTesting()
            sidebarScroll.contentView.scroll(to: NSPoint(x: 0, y: y))
            sidebarScroll.reflectScrolledClipView(sidebarScroll.contentView)
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            scrollFrameMs.append((CACurrentMediaTime() - t0) * 1000)
        }
        let sidebarBodyDelta = ChatScrollProfiler.sidebarViewBodyCount

        let layoutStart = CACurrentMediaTime()
        for _ in 0..<20 {
            _ = store.sidebarLayout
        }
        let layout20Ms = (CACurrentMediaTime() - layoutStart) * 1000

        let sorted = scrollFrameMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        let maxMs = sorted.last ?? 0
        print(String(format: "SidebarScrollBenchmark scroll(n=%d): p50=%.2fms p95=%.2fms max=%.2fms | sidebarLayout(20x)=%.2fms sidebarBody=%d",
                     sorted.count, p50, p95, maxMs, layout20Ms, sidebarBodyDelta))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            #expect(p50 < 25.0, "Sidebar scroll p50 \(p50)ms exceeded 25ms budget")
            #expect(p95 < 60.0, "Sidebar scroll p95 \(p95)ms exceeded 60ms budget")
            #expect(maxMs < 120.0, "Sidebar scroll max \(maxMs)ms exceeded 120ms budget")
            #expect(layout20Ms < 25.0, "20x sidebarLayout computation \(layout20Ms)ms exceeded 25ms cache budget")
            #expect(sidebarBodyDelta == 0, "SidebarView.body evaluated \(sidebarBodyDelta) times during pure scrolling")
        }
    }

    @Test func fastTranscriptScrollLatencyMeetsBudget() async throws {
        let (store, heavyBots, destinations) = Self.makeHeavyFixtureStore()
        let activeBot = heavyBots[0] // 4,500 rich messages
        // Add active helpers and an answering turn so sidebar/clock/status mirror a live 32-bot workspace.
        Self.seedActiveHelpers(in: store, bots: Array(heavyBots.prefix(4)))
        store.beginTurn(in: heavyBots[1], bot: heavyBots[1], assistant: heavyBots[1].messages.last)
        store.showInfo = true
        store.infoTab = .overview
        store.open(activeBot, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        let targetRow = try #require(destinations[activeBot.id])
        let readyDeadline = ContinuousClock.now.advanced(by: .seconds(15))
        while !Self.ready(host, row: targetRow) || store.chatScroll.isExpanding(activeBot.id) {
            try #require(ContinuousClock.now < readyDeadline)
            try await Task.sleep(for: .milliseconds(5))
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
        }

        let transcriptScroll = try #require(
            Self.scrollViews(in: host).first { sv in
                sv.bounds.width > 350 && (sv.documentView?.frame.height ?? 0) > sv.contentView.bounds.height * 2
            },
            "Expected scrollable transcript NSScrollView"
        )

        // Ensure clip view has settled at bottom.
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        // Mark user upward scroll intent (mirroring MessageSelection's wheel/scroller monitor in the live app).
        store.chatScroll.personScrolled(activeBot.id, delta: 1)
        ChatScrollProfiler.reset()
        let layoutBefore = host.layoutCount

        // Simulate rapid continuous scrolling: 80 frames upward (crossing multiple growEarlier + trim boundaries),
        // then 80 frames rapidly back down to the bottom (crossing growLater + atBottom).
        var scrollFrameMs: [Double] = []
        var y = transcriptScroll.contentView.bounds.origin.y
        let step: CGFloat = 600
        let totalFrames = 160

        for frame in 0..<totalFrames {
            let docHeight = transcriptScroll.documentView?.frame.height ?? 0
            let clipHeight = transcriptScroll.contentView.bounds.height
            let maxY = max(0, docHeight - clipHeight)
            let isFlipped = transcriptScroll.contentView.isFlipped
            let goingUp = frame < 80
            let deltaY: CGFloat = goingUp ? (isFlipped ? -step : step) : (isFlipped ? step : -step)
            y = min(maxY, max(0, y + deltaY))

            let t0 = CACurrentMediaTime()
            transcriptScroll.contentView.scroll(to: NSPoint(x: 0, y: y))
            transcriptScroll.reflectScrolledClipView(transcriptScroll.contentView)
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            scrollFrameMs.append((CACurrentMediaTime() - t0) * 1000)
            // Follow any anchor compensation applied to bounds.origin.y during prefetch.
            y = transcriptScroll.contentView.bounds.origin.y
        }

        let sorted = scrollFrameMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        let maxMs = sorted.last ?? 0
        let layoutDelta = host.layoutCount - layoutBefore
        print(String(
            format: "FastTranscriptScrollBenchmark frames(n=%d): p50=%.2fms p95=%.2fms max=%.2fms | layouts=%d chatFrames=%d measured=%d chatBody=%d sidebarBody=%d msgRowBody=%d selRowBody=%d prefetches=%d",
            sorted.count, p50, p95, maxMs, layoutDelta,
            ChatScrollProfiler.chatFramesReduceCount,
            ChatScrollProfiler.viewportMeasuredCount,
            ChatScrollProfiler.chatViewBodyCount,
            ChatScrollProfiler.sidebarViewBodyCount,
            ChatScrollProfiler.messageRowBodyCount,
            ChatScrollProfiler.selectableRowBodyCount,
            ChatScrollProfiler.prefetchCount
        ))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            // Side-by-side baseline on mini-m4 under background load measured origin/main (v0.8.181) at p50=35.75ms
            // and this branch at p50=35.42-35.57ms (p95=42.01-42.23ms); keep p50 at 40ms alongside the 45ms p95 budget.
            #expect(p50 < 40.0, "Fast transcript scroll p50 \(p50)ms exceeded 40ms budget")
            #expect(p95 < 45.0, "Fast transcript scroll p95 \(p95)ms exceeded 45ms budget")
            #expect(maxMs < 120.0, "Fast transcript scroll max \(maxMs)ms exceeded 120ms budget")
            #expect(ChatScrollProfiler.chatFramesReduceCount == 0, "Expected 0 ChatFrames reduces during scroll")
            #expect(ChatScrollProfiler.viewportMeasuredCount == 0, "Expected 0 SwiftUI preference measured() calls during scroll")
            #expect(ChatScrollProfiler.chatViewBodyCount == 0, "Expected 0 ChatView.body evaluations during scroll")
            #expect(ChatScrollProfiler.sidebarViewBodyCount == 0, "Expected 0 SidebarView.body evaluations during transcript scroll")
        }
    }

    @Test func composerTypingAndDraftIsolationMeetsBudget() async throws {
        let (store, heavyBots, _) = Self.makeHeavyFixtureStore()
        let activeBot = heavyBots[0]
        let bystanderEntry = store.drafts.entry(for: heavyBots[1].id)
        store.showInfo = true
        store.open(activeBot, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        _ = store.attentionCache.snapshot([:])
        let attentionBuildsBefore = store.attentionCache.builds
        let bystanderBefore = bystanderEntry.text

        var keystrokeMs: [Double] = []
        var typed = ""
        for i in 0..<40 {
            typed.append(i.isMultiple(of: 8) ? " " : "a")
            let t0 = CACurrentMediaTime()
            store.drafts.set(typed, for: activeBot.id)
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            keystrokeMs.append((CACurrentMediaTime() - t0) * 1000)
        }

        _ = store.attentionCache.snapshot([:])
        let attentionDelta = store.attentionCache.builds - attentionBuildsBefore
        #expect(bystanderEntry.text == bystanderBefore)

        let sorted = keystrokeMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        let maxMs = sorted.last ?? 0
        print(String(format: "ComposerTypingBenchmark keys(n=%d): p50=%.2fms p95=%.2fms max=%.2fms | attentionBuildsDelta=%d",
                     sorted.count, p50, p95, maxMs, attentionDelta))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            #expect(attentionDelta == 0, "Draft keystrokes should not rebuild fleet attention snapshot (delta=\(attentionDelta))")
            #expect(p50 < 25.0, "Composer typing p50 \(p50)ms exceeded 25ms budget")
            #expect(p95 < 50.0, "Composer typing p95 \(p95)ms exceeded 50ms budget")
            #expect(maxMs < 100.0, "Composer typing max \(maxMs)ms exceeded 100ms budget")
        }
    }

    @Test func liveFleetUpdatesAndTodoTicksMainActorBudget() async throws {
        let (store, heavyBots, _) = Self.makeHeavyFixtureStore()
        let activeBot = heavyBots[0]
        let serverID = store.herdrServer(for: activeBot).id
        let streaming = ChatMessage(role: .assistant, content: "Working on diagnostics…", isStreaming: true)
        activeBot.messages.append(streaming)
        store.showInfo = true
        store.open(activeBot, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        _ = store.attentionCache.snapshot([:])
        let buildsBefore = store.attentionCache.builds

        var tickMs: [Double] = []
        for i in 0..<30 {
            let t0 = CACurrentMediaTime()
            streaming.content += " token_\(i)"
            streaming.metadata["status"] = "run_\(i % 3)"
            store.liveSteps[activeBot.id] = [
                HerdrTodoStep(title: "Profile MainActor", status: "done"),
                HerdrTodoStep(title: "Stream tick \(i)", status: "in_progress")
            ]
            if i.isMultiple(of: 3) {
                let helper = HerdrClient.Helper(
                    address: "127.0.0.1:9100",
                    createdMs: 1_765_000_000_000,
                    name: "helper-bench",
                    template: "claude",
                    task: "Tick \(i)",
                    state: "live"
                )
                let helpers = HerdrClient.Helpers(
                    core: "core-1",
                    parent: HerdrClient.AgentRef(address: "127.0.0.1:9001", createdMs: 1_765_000_000_000),
                    helpers: [helper]
                )
                store.herdrLive(.helpers(helpers), botID: heavyBots[1].id, server: serverID)
            }
            if i.isMultiple(of: 5), let fleet = store.fleetTodosByServer[serverID] {
                store.fleetTodosByServer[serverID] = FleetTodosResponse(
                    generatedMs: fleet.generatedMs + 1000,
                    promises: fleet.promises,
                    handoffs: fleet.handoffs,
                    goals: fleet.goals,
                    checkins: fleet.checkins,
                    liveChecklists: fleet.liveChecklists,
                    todos: fleet.todos
                )
            }
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            tickMs.append((CACurrentMediaTime() - t0) * 1000)
        }

        _ = store.attentionCache.snapshot([:])
        let attentionDelta = store.attentionCache.builds - buildsBefore
        let sorted = tickMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        let maxMs = sorted.last ?? 0
        print(String(format: "LiveTicksBenchmark ticks(n=%d): p50=%.2fms p95=%.2fms max=%.2fms | attentionBuildsDelta=%d",
                     sorted.count, p50, p95, maxMs, attentionDelta))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            #expect(p50 < 95.0, "Live tick p50 \(p50)ms exceeded 95ms budget")
            #expect(p95 < 140.0, "Live tick p95 \(p95)ms exceeded 140ms budget")
            #expect(maxMs < 220.0, "Live tick max \(maxMs)ms exceeded 220ms budget")
        }
    }

    @Test func idleLayoutAndInvalidationIsolationUnderLiveAvatarsAndPolls() async throws {
        let (store, heavyBots, _) = Self.makeHeavyFixtureStore()
        let activeBot = heavyBots[0]
        let server = store.herdrServer(for: activeBot)
        store.showInfo = true
        store.infoTab = .todos
        store.open(activeBot, remember: false)

        let priorOverride = AvatarMotionSettings.shared.probeOverride
        AvatarMotionSettings.shared.probeOverride = .byContext
        AvatarActivity.shared.setCanIdleOverride(true)
        defer {
            AvatarMotionSettings.shared.probeOverride = priorOverride
            AvatarActivity.shared.setCanIdleOverride(nil)
        }

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        // Prime initial layout & caches cleanly.
        _ = store.attentionCache.snapshot([:])
        _ = store.retiredHerdrServers
        for bot in store.bots { _ = store.hasActiveCodingAgent(bot) }
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        #expect(BotAvatarClock.shared.subscriberCount >= 5, "Expected live idle avatars subscribed across sidebar/chat/inspector (count=\(BotAvatarClock.shared.subscriberCount))")

        let attentionBuildsBefore = store.attentionCache.builds
        let retiredBuildsBefore = store.lookupCaches.retiredServersBuilds
        let codingBuildsBefore = store.lookupCaches.activeCodingBotsBuilds
        let avatarHosts = Self.avatarContainerViews(in: host)
        #expect(avatarHosts.count >= 5, "Expected mounted AppKit BotAvatarCanvasHost containers (found \(avatarHosts.count))")
        #expect(avatarHosts.allSatisfy { $0.subviews.isEmpty }, "Expected pure AppKit BotAvatarNSView leaves with 0 child NSHostingViews")
        let layoutCountBefore = host.layoutCount
        let drawsBefore = BotAvatarClock.shared.stats.draws

        // 1. 48 clock ticks (2s @ 24Hz) must redraw via pure AppKit display without triggering NSWindow/NSHostingView layout.
        var clockTickMs: [Double] = []
        for _ in 0..<48 {
            let t0 = CACurrentMediaTime()
            BotAvatarClock.shared.advanceFrameForTesting()
            #expect(!host.needsLayout, "BotAvatarClock tick must never dirty root NSHostingView needsLayout")
            Self.displayDirtySubtree(host)
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            clockTickMs.append((CACurrentMediaTime() - t0) * 1000)
        }
        let avatarLayoutDelta = host.layoutCount - layoutCountBefore
        let avatarDrawsDelta = BotAvatarClock.shared.stats.draws - drawsBefore

        // 2. 20 background presence token/cost polls + focus clears must not trigger attention rebuilds or layout spikes.
        var pollTickMs: [Double] = []
        for i in 0..<20 {
            let pollBot = heavyBots[i % heavyBots.count]
            let t0 = CACurrentMediaTime()
            store.herdrAgentPresence[pollBot.id] = HerdrAgentPresence(
                server: server,
                agent: HerdrClient.Agent(
                    address: "127.0.0.1:9001",
                    name: pollBot.herdrAgentName,
                    state: "ready",
                    createdMs: 1_765_000_000_000,
                    template: "claude",
                    status: nil,
                    sessionUsage: HerdrClient.SessionUsage(
                        contextTokens: 32_000 + Int64(i) * 100,
                        windowTokens: 100_000,
                        totalTokens: 15_400 + Int64(i) * 25,
                        opencodeCostUsd: 0.14 + Double(i) * 0.002
                    )
                ),
                program: "Claude"
            )
            store.composerFocus = pollBot.id
            store.composerFocus = nil
            _ = store.retiredHerdrServers
            for bot in store.bots { _ = store.hasActiveCodingAgent(bot) }
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            pollTickMs.append((CACurrentMediaTime() - t0) * 1000)
        }

        _ = store.attentionCache.snapshot([:])
        let attentionDelta = store.attentionCache.builds - attentionBuildsBefore
        let retiredDelta = store.lookupCaches.retiredServersBuilds - retiredBuildsBefore
        let codingDelta = store.lookupCaches.activeCodingBotsBuilds - codingBuildsBefore

        let clockSorted = clockTickMs.sorted()
        let pollSorted = pollTickMs.sorted()
        let clockP50 = Self.percentile(clockSorted, 0.50)
        let clockMax = clockSorted.last ?? 0
        let pollP50 = Self.percentile(pollSorted, 0.50)
        let pollP95 = Self.percentile(pollSorted, 0.95)
        let pollMax = pollSorted.last ?? 0
        print(String(format: "IdleIsolationBenchmark avatarTicks(n=%d): p50=%.2fms max=%.2fms | pollTicks(n=%d): p50=%.2fms p95=%.2fms max=%.2fms | attentionDelta=%d retiredDelta=%d codingDelta=%d",
                     clockSorted.count, clockP50, clockMax,
                     pollSorted.count, pollP50, pollP95, pollMax,
                     attentionDelta, retiredDelta, codingDelta))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            #expect(avatarLayoutDelta == 0, "Expected 0 NSWindow/NSHostingView layout passes across 48 avatar ticks (delta=\(avatarLayoutDelta))")
            #expect(avatarDrawsDelta > 0, "Expected AppKit avatar NSViews to draw on clock ticks (drawsDelta=\(avatarDrawsDelta))")
            #expect(attentionDelta == 0, "Idle avatar ticks and token/focus polls should not rebuild attention snapshot (delta=\(attentionDelta))")
            #expect(retiredDelta == 0, "retiredHerdrServers cache should hit with no Settings changes (delta=\(retiredDelta))")
            #expect(codingDelta == 0, "activeCodingBots cache should hit while herdrHelpers did not change (delta=\(codingDelta))")
            #expect(clockP50 < 10.0, "Idle avatar tick p50 \(clockP50)ms exceeded 10ms budget")
            #expect(clockMax < 25.0, "Idle avatar tick max \(clockMax)ms exceeded 25ms budget")
            #expect(pollP50 < 10.0, "Idle poll tick p50 \(pollP50)ms exceeded 10ms budget")
            #expect(pollP95 < 20.0, "Idle poll tick p95 \(pollP95)ms exceeded 20ms budget")
        }
    }

    @Test func applyServerCardsRepeatPollIsZeroParseAndSubMillisecond() {
        let (store, _, _) = Self.makeHeavyFixtureStore()
        let server = store.herdrServer(for: store.bots[0])
        var cards: [HerdrServerCard] = []
        var nextID = 1
        for bot in store.bots {
            let botID = bot.id.uuidString.lowercased()
            for row in bot.messages where row.role == .assistant {
                guard let journalStr = row.metadata["herdrJournal"]?.split(separator: ":").last,
                      let journal = Int(journalStr),
                      row.content.contains("```choices") else { continue }
                cards.append(HerdrServerCard(
                    id: nextID,
                    bot: botID,
                    journal: journal,
                    card: 0,
                    state: "withdrawn",
                    reason: "Withdrawn",
                    note: "done",
                    askedMs: 1_765_000_000_000,
                    question: "Should \(bot.name) proceed?",
                    options: ["Proceed", "Hold"]
                ))
                nextID += 1
            }
        }
        #expect(cards.count >= 50)
        #expect(store.applyServerCards(cards, on: server))

        let evalsBefore = store.lookupCaches.serverCardsEvaluations
        let parsesBefore = ChoiceLifecycle.cardParseCount
        var repeatMs: [Double] = []
        for _ in 0..<20 {
            let t0 = CACurrentMediaTime()
            let changed = store.applyServerCards(cards, on: server)
            repeatMs.append((CACurrentMediaTime() - t0) * 1000)
            #expect(!changed)
        }
        let maxMs = repeatMs.max() ?? 0
        let p50Ms = Self.percentile(repeatMs.sorted(), 0.50)
        print(String(format: "ApplyServerCardsRepeatPollBenchmark cards=%d: p50=%.4fms max=%.4fms", cards.count, p50Ms, maxMs))
        #expect(store.lookupCaches.serverCardsEvaluations == evalsBefore, "Repeat poll with identical cards must short-circuit in O(1)")
        #expect(ChoiceLifecycle.cardParseCount == parsesBefore, "Repeat poll with identical cards must perform 0 markdown parses")
        #expect(maxMs < 0.5, "Repeat poll took \(maxMs)ms, expected <0.5ms")
    }

    @Test func postSwitchExpansionMeetsFrameSpikeBudget() async throws {
        let (store, heavyBots, destinations) = Self.makeHeavyFixtureStore()
        store.showInfo = true
        store.infoTab = .overview

        let starter = store.bots[10]
        store.open(starter, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        // Warm starter once so ScrollView & caches are initialized cleanly.
        store.openAndFocusComposer(.bot(starter))
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()

        var openMsList: [Double] = []
        var initialSwitchMsList: [Double] = []
        var postSwitchFrameMs: [Double] = []

        for bot in heavyBots.prefix(4) {
            let targetRow = try #require(destinations[bot.id])
            let tStart = CACurrentMediaTime()
            store.openAndFocusComposer(.bot(bot))
            let tOpen = CACurrentMediaTime()
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            let deadline = ContinuousClock.now.advanced(by: .seconds(15))
            while !Self.ready(host, row: targetRow) {
                try #require(ContinuousClock.now < deadline)
                try await Task.sleep(for: .milliseconds(1))
                window.displayIfNeeded()
                host.layoutSubtreeIfNeeded()
                CATransaction.flush()
            }
            openMsList.append((tOpen - tStart) * 1000)
            initialSwitchMsList.append((CACurrentMediaTime() - tStart) * 1000)

            // Pump frames until post-switch transcript expansion (batched mounting + text-view upgrades) completes,
            // measuring both main-thread wake overshoot across the 16ms sleep interval and the frame render pass.
            let targetSleepMs = 16.0
            let expandDeadline = ContinuousClock.now.advanced(by: .seconds(5))
            var completed = false
            while ContinuousClock.now < expandDeadline {
                let beforeSleep = CACurrentMediaTime()
                try await Task.sleep(for: .milliseconds(16))
                let wakeOvershootMs = max(0, (CACurrentMediaTime() - beforeSleep) * 1000 - targetSleepMs)
                let f0 = CACurrentMediaTime()
                window.displayIfNeeded()
                host.layoutSubtreeIfNeeded()
                CATransaction.flush()
                let frameRenderMs = (CACurrentMediaTime() - f0) * 1000
                postSwitchFrameMs.append(wakeOvershootMs + frameRenderMs)
                if !store.chatScroll.isExpanding(bot.id) {
                    completed = true
                    break
                }
            }
            #expect(completed, "Transcript expansion did not complete within 5s for \(bot.name)")
        }

        let openP50 = Self.percentile(openMsList.sorted(), 0.50)
        let switchSorted = initialSwitchMsList.sorted()
        let postSorted = postSwitchFrameMs.sorted()
        let switchP50 = Self.percentile(switchSorted, 0.50)
        let switchMax = switchSorted.last ?? 0
        let postP50 = Self.percentile(postSorted, 0.50)
        let postP95 = Self.percentile(postSorted, 0.95)
        let postMax = postSorted.last ?? 0
        print(String(format: "PostSwitchExpansionBenchmark switches(n=%d): openP50=%.2fms switchP50=%.2fms switchMax=%.2fms | postFrames(n=%d): p50=%.2fms p95=%.2fms max=%.2fms",
                     switchSorted.count, openP50, switchP50, switchMax,
                     postSorted.count, postP50, postP95, postMax))

        if ProcessInfo.processInfo.environment["SWARM_BENCHMARK_NO_ASSERT"] != "1" {
            #expect(switchP50 < 400.0, "Initial switch p50 \(switchP50)ms exceeded 400ms budget")
            #expect(postP95 < 160.0, "Post-switch expansion frame p95 \(postP95)ms exceeded 160ms budget")
            #expect(postMax < 300.0, "Post-switch expansion max single-frame spike \(postMax)ms exceeded 300ms budget")
        }
    }

    @MainActor @Test func liveDurationTickerSwitchesCadenceAndRefreshesOnVisibilityChange() {
        let visibility = PassthroughSubject<Bool, Never>()
        let ticker = LiveDurationTicker(visible: visibility.eraseToAnyPublisher(), initialInFront: false)
        var ticks = 0
        let token = NSObject()
        ticker.add(ObjectIdentifier(token)) { _ in ticks += 1 }
        #expect(ticker.timerInterval == 60)
        #expect(ticks == 0)

        visibility.send(true)
        #expect(ticker.timerInterval == 1)
        #expect(ticks == 1)

        visibility.send(false)
        #expect(ticker.timerInterval == 60)
        #expect(ticks == 1)

        ticker.remove(ObjectIdentifier(token))
        #expect(ticker.timerInterval == 0)
    }

    @Test func warmPoolLRUEvictionAndDeletionCleanupHasZeroLeaks() async throws {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.grokBotPresent = false
        store.showInfo = true
        let total = WarmBotPoolController.capacity + 4

        struct PoolHarness: View {
            @ObservedObject var controller: WarmBotPoolController
            let store: AppStore
            var body: some View {
                let bot = store.selectedBot
                HStack(spacing: 0) {
                    WarmChatPoolRepresentable(controller: controller, store: store, activeBot: bot)
                    WarmInspectorPoolRepresentable(
                        controller: controller,
                        store: store,
                        activeBot: bot,
                        infoTab: store.infoTab,
                        isVisible: bot != nil
                    )
                }
                .environment(\.storeRelay, store.sharedRelay)
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
                .frame(width: 1000, height: 640)
            }
        }

        let controller = WarmBotPoolController()
        let host = NSHostingView(rootView: PoolHarness(controller: controller, store: store))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1000, height: 640),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        defer {
            controller.tearDownAll()
            window.contentView = nil
            window.close()
        }

        weak var weakEvicted0: Bot?
        weak var weakEvicted1: Bot?
        weak var weakDeletedWarm: Bot?
        weak var weakDeletedActive: Bot?
        var evicted0ID = UUID()
        var evicted1ID = UUID()
        var warmTargetID = UUID()
        var activeTargetID = UUID()

        func populateAndExercise() {
            var created: [Bot] = []
            for i in 0..<total {
                let bot = Bot(name: "Pool-\(i)", backend: .mock, messages: [
                    ChatMessage(role: .user, content: "Hello \(i)"),
                    ChatMessage(role: .assistant, content: "Reply \(i)", turnState: .finished)
                ])
                created.append(bot)
            }
            store.bots = created
            evicted0ID = created[0].id
            evicted1ID = created[1].id
            warmTargetID = created[total - 3].id
            activeTargetID = created[total - 1].id
            weakEvicted0 = created[0]
            weakEvicted1 = created[1]
            weakDeletedWarm = created[total - 3]
            weakDeletedActive = created[total - 1]

            for bot in created {
                store.open(bot, remember: false)
                window.displayIfNeeded()
                host.layoutSubtreeIfNeeded()
                CATransaction.flush()
            }
        }

        populateAndExercise()

        #expect(controller.cachedChatCount == WarmBotPoolController.capacity)
        #expect(controller.cachedInspectorCount == WarmBotPoolController.capacity)
        #expect(!controller.cachedBotIDs.contains(evicted0ID))
        #expect(!controller.cachedBotIDs.contains(evicted1ID))
        #expect(controller.isChatActive(activeTargetID))
        #expect(controller.isInspectorActive(activeTargetID))

        // Drop store references to evicted bots 0 & 1; the pool must have already released them.
        store.bots.removeAll { $0.id == evicted0ID || $0.id == evicted1ID }
        try await Task.sleep(for: .milliseconds(20))
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        #expect(weakEvicted0 == nil, "LRU-evicted bot 0 leaked a strong reference")
        #expect(weakEvicted1 == nil, "LRU-evicted bot 1 leaked a strong reference")

        // Delete a warm hidden bot -> immediate eviction via store.$bots reconciliation & zero leak.
        if let warmBot = store.bots.first(where: { $0.id == warmTargetID }) {
            store.delete(warmBot)
        }
        #expect(!controller.cachedBotIDs.contains(warmTargetID))
        try await Task.sleep(for: .milliseconds(20))
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        #expect(weakDeletedWarm == nil, "Deleted warm bot leaked a strong reference")

        // Delete the currently active pooled bot -> evicts cleanly and advances without crashing.
        if let activeBot = store.bots.first(where: { $0.id == activeTargetID }) {
            store.delete(activeBot)
        }
        #expect(!controller.cachedBotIDs.contains(activeTargetID))
        #expect(!controller.isChatActive(activeTargetID))
        #expect(!controller.isInspectorActive(activeTargetID))
        try await Task.sleep(for: .milliseconds(20))
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        #expect(weakDeletedActive == nil, "Deleted active pooled bot leaked a strong reference")
    }

    @Test func warmPoolHiddenUpdatesPreserveBottomPinningAndIsolateBroadcasts() async throws {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.grokBotPresent = false
        store.showInfo = true

        func makeMessages(prefix: String, count: Int) -> [ChatMessage] {
            (0..<count).map { idx in
                ChatMessage(
                    role: idx.isMultiple(of: 2) ? .user : .assistant,
                    content: "\(prefix) message #\(idx) with markdown **bold** and `code`.",
                    turnState: idx.isMultiple(of: 2) ? nil : .finished
                )
            }
        }

        let botA = Bot(name: "Alpha", backend: .mock, messages: makeMessages(prefix: "Alpha", count: 80))
        let botB = Bot(name: "Beta", backend: .mock, messages: makeMessages(prefix: "Beta", count: 80))
        store.bots = [botA, botB]
        let initialLastA = try #require(botA.messages.last?.id)
        let lastB = try #require(botB.messages.last?.id)
        store.open(botA, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        // Verify StoreRelay suppresses unrelated broadcasts while hidden and catches up on reveal.
        let hiddenRelay = StoreRelay(store: store, bot: botA, active: false)
        var relayEmissions = 0
        let cancellable = hiddenRelay.objectWillChange.sink { _ in relayEmissions += 1 }
        defer { cancellable.cancel() }
        store.objectWillChange.send()
        botB.objectWillChange.send()
        store.chatScroll.objectWillChange.send()
        #expect(relayEmissions == 0, "Hidden StoreRelay must suppress unrelated broadcasts")
        let revealOutcome = hiddenRelay.setActive(true)
        #expect(revealOutcome.synced)
        #expect(relayEmissions == 1)

        // Wait for Bot A's initial bottom row to appear and verify draft isolation.
        let deadline1 = ContinuousClock.now.advanced(by: .seconds(10))
        while !Self.ready(host, row: initialLastA) {
            try #require(ContinuousClock.now < deadline1)
            try await Task.sleep(for: .milliseconds(2))
            window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        }
        #expect(store.chatScroll.follows(botA.id))
        store.drafts.set("unsent draft for alpha", for: botA.id)

        // Switch to Bot B and settle so Bot A moves to warm hidden pool.
        store.openAndFocusComposer(.bot(botB))
        let deadline2 = ContinuousClock.now.advanced(by: .seconds(10))
        while !Self.ready(host, row: lastB) {
            try #require(ContinuousClock.now < deadline2)
            try await Task.sleep(for: .milliseconds(2))
            window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        }
        #expect(!Self.ready(host, row: initialLastA), "Hidden Bot A rows should no longer be visible while Bot B is active")

        // While Bot A is hidden in the pool, new messages arrive on A.
        var appendedLastID = UUID()
        for idx in 1...3 {
            let newMsg = ChatMessage(
                role: .assistant,
                content: "Alpha arrived while hidden #\(idx)",
                turnState: .finished
            )
            botA.messages.append(newMsg)
            appendedLastID = newMsg.id
        }
        store.chatScroll.arrived(botA.id, count: 3)

        // Return to Bot A -> newly arrived message must render cleanly and remain pinned to bottom.
        store.openAndFocusComposer(.bot(botA))
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        let deadline3 = ContinuousClock.now.advanced(by: .seconds(10))
        while !Self.ready(host, row: appendedLastID) {
            try #require(ContinuousClock.now < deadline3, "Timed out waiting for newly arrived message on revealed warm bot")
            try await Task.sleep(for: .milliseconds(2))
            window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        }
        #expect(store.chatScroll.follows(botA.id), "Warm bot previously at bottom should stay pinned to bottom after receiving messages while hidden")
        #expect(store.drafts.text(for: botA.id) == "unsent draft for alpha")
        #expect(!Self.ready(host, row: lastB))
    }
}
