import AppKit
import Combine
import Darwin
import QuartzCore
import SwiftUI
import Testing
@preconcurrency import BotAvatarsKit
@testable import AgentApp

@MainActor @Suite(.serialized) struct CPUBudgetBenchmarkTests {
    private static func threadCPUMs() -> Double {
        var ts = timespec()
        clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts)
        return Double(ts.tv_sec) * 1000.0 + Double(ts.tv_nsec) / 1_000_000.0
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

    private static func makeHeavy32BotStore() -> (store: AppStore, heavyBots: [Bot], destinations: [UUID: UUID]) {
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
            bot.botDescription = "Benchmark agent \(botIndex)."
            bot.persona = "Be concise and verify every change."
            if botIndex == 0 { store.setCanManageBots(bot, true) }
            store.setHerdrServer(server.id, for: bot)

            var rows: [ChatMessage] = []
            rows.reserveCapacity(msgCount)
            var lastUserID: UUID?

            for i in 0..<msgCount {
                let ts = baseDate.addingTimeInterval(Double(i) * 30)
                if i % 5 == 0 {
                    rows.append(ChatMessage(
                        role: .system,
                        content: "Bot-\((botIndex + 1) % counts.count) asked Bot-\(botIndex) to verify build #\(i).",
                        createdAt: ts,
                        metadata: [
                            "herdrExchangeTitle": "Bot-\((botIndex + 1) % counts.count) → Bot-\(botIndex) · Ask",
                            "herdrExchangeFrom": "Bot-\((botIndex + 1) % counts.count)",
                            "herdrExchangeTo": bot.name,
                            "herdrExchangeKind": "ask",
                            "herdrExchangeState": "answered",
                            "herdrTeamEntry": "\(server.id):\(i)",
                            "herdrHistoryPlaced": String(ts.timeIntervalSince1970)
                        ]
                    ))
                } else if i % 5 == 1 {
                    let row = ChatMessage(
                        role: .user,
                        content: "Please check step \(i) in [module-\(i)](https://example.org/mod/\(i)) and verify latency.",
                        createdAt: ts,
                        metadata: ["herdrTeamEntry": "\(server.id):\(i)", "herdrHistoryPlaced": String(ts.timeIntervalSince1970)]
                    )
                    lastUserID = row.id
                    rows.append(row)
                } else {
                    var text = """
                    ## Status Update \(i)
                    Completed check **#\(i)** across `Sources/AgentApp/Views` and verified https://example.org/build/\(i).

                    - Checked [transcript cache](https://example.org/cache/\(i))
                    - Verified `ChatViewport` range & scroll anchor
                    """
                    if i % 3 == 0 {
                        text += """

                        ```swift
                        func checkItem_\(i)(_ count: Int) -> Int { count * 2 + \(i) }
                        ```
                        """
                    }
                    var meta: [String: String] = [
                        "herdrJournal": "\(server.id):\(i)",
                        "herdrTeamEntry": "\(server.id):\(i)",
                        "herdrHistoryPlaced": String(ts.timeIntervalSince1970)
                    ]
                    if let lastUserID { meta[TurnKey.forUser] = lastUserID.uuidString }
                    rows.append(ChatMessage(
                        role: .assistant,
                        content: text,
                        createdAt: ts,
                        metadata: meta,
                        replyToID: i % 10 == 2 ? lastUserID : nil,
                        turnState: .finished
                    ))
                }
            }
            if let last = rows.last { destinations[bot.id] = last.id }
            bot.messages = rows
            bots.append(bot)
        }
        store.bots = bots

        let todos: [FleetBotTodo] = bots.prefix(16).enumerated().flatMap { idx, bot in
            let bID = bot.id.uuidString.lowercased()
            return [
                FleetBotTodo(id: idx * 10 + 1, botID: bID, botName: bot.name, title: "Investigate CPU sink \(idx)", status: "in_progress", source: "bot", createdMs: 1_765_000_000_000, updatedMs: 1_765_000_100_000),
                FleetBotTodo(id: idx * 10 + 2, botID: bID, botName: bot.name, title: "Verify benchmark p95 \(idx)", status: "queued", source: "user", eta: "10m", createdMs: 1_765_000_050_000, updatedMs: 1_765_000_050_000),
                FleetBotTodo(id: idx * 10 + 3, botID: bID, botName: bot.name, title: "Prior audit pass \(idx)", status: "done", source: "helper", createdMs: 1_764_900_000_000, updatedMs: 1_764_950_000_000, completedMs: 1_764_950_000_000)
            ]
        }
        store.fleetTodosByServer[server.id] = FleetTodosResponse(
            generatedMs: 1_765_000_200_000,
            promises: [FleetPromiseTodo(id: 1, botID: bots[0].id.uuidString.lowercased(), botName: bots[0].name, text: "Send CPU report", dueMs: 1_765_086_400_000, createdMs: 1_765_000_000_000, overdue: false)],
            handoffs: [],
            goals: [FleetGoalTodo(id: 1, botID: bots[1].id.uuidString.lowercased(), botName: bots[1].name, objective: "Keep idle CPU low", state: "running", pause: nil, detail: "Profiling", updatedMs: 1_765_000_100_000)],
            checkins: [],
            liveChecklists: [FleetLiveChecklist(botID: bots[0].id.uuidString.lowercased(), botName: bots[0].name, launchKey: "chk-0", steps: [
                HerdrTodoStep(title: "Audit avatars", status: "done"),
                HerdrTodoStep(title: "Reduce polling churn", status: "in_progress"),
                HerdrTodoStep(title: "Verify CPU budget", status: "pending")
            ])],
            todos: todos
        )
        for bot in bots.prefix(12) {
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

    private static func displayDirtySubtree(_ view: NSView) {
        if view.needsDisplay {
            view.displayIfNeeded()
        }
        view.layer?.displayIfNeeded()
        for child in view.subviews {
            displayDirtySubtree(child)
        }
    }

    private static func scrollViews(in view: NSView) -> [NSScrollView] {
        var found: [NSScrollView] = []
        if let sv = view as? NSScrollView { found.append(sv) }
        for child in view.subviews { found.append(contentsOf: scrollViews(in: child)) }
        return found
    }

    private static func ready(_ view: NSView, row: UUID) -> Bool {
        if let text = view as? TranscriptTextView,
           text.row == .message(row),
           !text.visibleRect.intersection(text.bounds).isEmpty {
            return true
        }
        return view.subviews.contains { ready($0, row: row) }
    }

    @Test func idleAvatar32BotCPUBudget() async throws {
        let (store, heavyBots, _) = Self.makeHeavy32BotStore()
        store.showInfo = true
        store.infoTab = .overview
        store.open(heavyBots[0], remember: false)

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

        // Scroll sidebar partway so some avatars are visible and many are offscreen in the clip view.
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        try #require(BotAvatarClock.shared.subscriberCount >= 5)

        // Warm 2 frames so caches/layers initialize.
        for _ in 0..<2 {
            BotAvatarClock.shared.advanceFrameForTesting()
            Self.displayDirtySubtree(host)
            CATransaction.flush()
        }

        // 1. Pure idle: 120 clock frames (5s @ 24Hz)
        BotAvatarClock.shared.stats.reset()
        let layoutBefore = host.layoutCount
        let cpu0 = Self.threadCPUMs()
        let wall0 = CACurrentMediaTime()
        for _ in 0..<120 {
            BotAvatarClock.shared.advanceFrameForTesting(dt: 1.0 / 24.0)
            Self.displayDirtySubtree(host)
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
        }
        let idleWallMs = (CACurrentMediaTime() - wall0) * 1000
        let idleCPUMs = Self.threadCPUMs() - cpu0
        let idleStats = BotAvatarClock.shared.stats
        let idleLayoutDelta = host.layoutCount - layoutBefore

        // 2. Mixed workload: 2 working bots + remaining idle (60 clock frames = 2.5s @ 24Hz)
        store.beginTurn(in: heavyBots[0], bot: heavyBots[0], assistant: heavyBots[0].messages.last)
        store.beginTurn(in: heavyBots[1], bot: heavyBots[1], assistant: heavyBots[1].messages.last)
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        BotAvatarClock.shared.stats.reset()
        let mixCpu0 = Self.threadCPUMs()
        let mixWall0 = CACurrentMediaTime()
        for _ in 0..<60 {
            BotAvatarClock.shared.advanceFrameForTesting(dt: 1.0 / 24.0)
            Self.displayDirtySubtree(host)
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
        }
        let mixWallMs = (CACurrentMediaTime() - mixWall0) * 1000
        let mixCPUMs = Self.threadCPUMs() - mixCpu0
        let mixStats = BotAvatarClock.shared.stats

        print(String(
            format: "CPUBudget_IdleAvatars(120f): cpu=%.2fms wall=%.2fms draws=%d ticks=%d drawCPU=%.2fms tickCPU=%.2fms subs=%d layouts=%d | Mixed(60f,2working): cpu=%.2fms wall=%.2fms draws=%d ticks=%d",
            idleCPUMs, idleWallMs, idleStats.draws, idleStats.ticks,
            idleStats.drawSeconds * 1000, idleStats.tickSeconds * 1000,
            BotAvatarClock.shared.subscriberCount, idleLayoutDelta,
            mixCPUMs, mixWallMs, mixStats.draws, mixStats.ticks
        ))

        #expect(idleLayoutDelta == 0)
        #expect(idleStats.draws > 0)
        #expect(mixStats.draws > 0)
    }

    @Test func pollTick3s5sMainThreadCPUBudget() async throws {
        let (store, heavyBots, _) = Self.makeHeavy32BotStore()
        let activeBot = heavyBots[0]
        let server = store.herdrServer(for: activeBot)
        store.showInfo = true
        store.infoTab = .todos
        store.open(activeBot, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        _ = store.attentionCache.snapshot([:])
        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()

        var broadcasts = 0
        let sub = store.objectWillChange.sink { broadcasts += 1 }
        defer { sub.cancel() }

        ChatScrollProfiler.reset()
        let buildsBefore = store.attentionCache.builds
        let layoutsBefore = host.layoutCount
        let cpu0 = Self.threadCPUMs()
        var tickWallMs: [Double] = []

        for i in 0..<30 {
            let t0 = CACurrentMediaTime()
            // 1. Presence token/cost updates across 12 bots (3s/12s workspace poll)
            var nextPresence = store.herdrAgentPresence
            for b in store.bots.prefix(12) {
                nextPresence[b.id] = HerdrAgentPresence(
                    server: server,
                    agent: HerdrClient.Agent(
                        address: "127.0.0.1:9001",
                        name: b.herdrAgentName,
                        state: "ready",
                        createdMs: 1_765_000_000_000,
                        template: "claude",
                        status: nil,
                        sessionUsage: HerdrClient.SessionUsage(
                            contextTokens: 32_000 + Int64(i) * 50,
                            windowTokens: 100_000,
                            totalTokens: 15_400 + Int64(i) * 10,
                            opencodeCostUsd: 0.14 + Double(i) * 0.001
                        )
                    ),
                    program: "Claude"
                )
            }
            store.herdrAgentPresence = nextPresence

            // 2. Live steps update on active + background bot
            store.liveSteps[activeBot.id] = [
                HerdrTodoStep(title: "Audit avatars", status: "done"),
                HerdrTodoStep(title: "Step tick \(i)", status: "in_progress")
            ]
            store.liveSteps[heavyBots[2].id] = [
                HerdrTodoStep(title: "Background task \(i)", status: "in_progress")
            ]

            // 3. Fleet todos 15s poll with bumped generatedMs (same items most ticks)
            if i.isMultiple(of: 2), let fleet = store.fleetTodosByServer[server.id] {
                store.fleetTodosByServer[server.id] = FleetTodosResponse(
                    generatedMs: fleet.generatedMs + 5000,
                    promises: fleet.promises,
                    handoffs: fleet.handoffs,
                    goals: fleet.goals,
                    checkins: fleet.checkins,
                    liveChecklists: fleet.liveChecklists,
                    todos: fleet.todos
                )
            }

            // 4. Unrelated background bot helper tick
            let helper = HerdrClient.Helper(
                address: "127.0.0.1:9100",
                createdMs: 1_765_000_000_000,
                name: "helper-bg",
                template: "claude",
                task: "Tick \(i)",
                state: "live"
            )
            store.herdrLive(
                .helpers(HerdrClient.Helpers(core: "core-1", parent: .init(address: "127.0.0.1:9001", createdMs: 1_765_000_000_000), helpers: [helper])),
                botID: heavyBots[1].id,
                server: server.id
            )

            // 5. Realistic reads done during row/composer updates
            for _ in 0..<10 { _ = store.attentionCache.snapshot([:]) }
            _ = store.todoMentionItems(for: activeBot)

            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            tickWallMs.append((CACurrentMediaTime() - t0) * 1000)
        }

        let totalCPUMs = Self.threadCPUMs() - cpu0
        let sorted = tickWallMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        let maxMs = sorted.last ?? 0
        let attentionDelta = store.attentionCache.builds - buildsBefore
        let layoutDelta = host.layoutCount - layoutsBefore

        print(String(
            format: "CPUBudget_PollTicks(30x): cpu=%.2fms wall_p50=%.2fms wall_p95=%.2fms wall_max=%.2fms | broadcasts=%d sidebarBody=%d chatBody=%d attentionBuilds=%d layouts=%d",
            totalCPUMs, p50, p95, maxMs,
            broadcasts, ChatScrollProfiler.sidebarViewBodyCount, ChatScrollProfiler.chatViewBodyCount,
            attentionDelta, layoutDelta
        ))
    }

    @Test func tokenStreamingMainThreadCPUBudget() async throws {
        let (store, heavyBots, _) = Self.makeHeavy32BotStore()
        let activeBot = heavyBots[0]
        let streaming = ChatMessage(role: .assistant, content: "", isStreaming: true)
        activeBot.messages.append(streaming)
        store.showInfo = true
        store.infoTab = .overview
        store.open(activeBot, remember: false)

        let (host, window) = Self.mountContentWindow(for: store)
        defer {
            window.contentView = nil
            window.close()
        }

        window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()

        var broadcasts = 0
        let sub = store.objectWillChange.sink { broadcasts += 1 }
        defer { sub.cancel() }

        ChatScrollProfiler.reset()
        let layoutsBefore = host.layoutCount
        let cpu0 = Self.threadCPUMs()
        var flushWallMs: [Double] = []

        let chunks = [
            "Investigating **CPU usage** across the 32-bot fleet. ",
            "Checked `BotAvatarClock`, `WorkspaceAttentionCache`, and `SidebarView` invalidation paths.\n\n",
            "- Measured idle avatar redraw frequency and CoreGraphics allocations\n",
            "- Audited `@Published` fan-out during 3s/5s/15s polling ticks\n\n",
            "```swift\nfunc measureTick(_ n: Int) -> Double { Double(n) * 0.5 }\n```\n\n",
            "Next paragraph confirms incremental streaming remains smooth without full-window relayout. "
        ]

        for i in 0..<60 {
            let t0 = CACurrentMediaTime()
            let chunk = chunks[i % chunks.count]
            _ = streaming.applyStreamedText(chunk, replacing: false, at: .now)
            if i.isMultiple(of: 5) {
                store.liveSteps[activeBot.id] = [
                    HerdrTodoStep(title: "Streaming step \(i)", status: "in_progress")
                ]
            }
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            flushWallMs.append((CACurrentMediaTime() - t0) * 1000)
        }

        let totalCPUMs = Self.threadCPUMs() - cpu0
        let sorted = flushWallMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        let maxMs = sorted.last ?? 0
        let layoutDelta = host.layoutCount - layoutsBefore

        print(String(
            format: "CPUBudget_TokenStreaming(60x): cpu=%.2fms wall_p50=%.2fms wall_p95=%.2fms wall_max=%.2fms | broadcasts=%d sidebarBody=%d chatBody=%d msgRowBody=%d layouts=%d",
            totalCPUMs, p50, p95, maxMs,
            broadcasts, ChatScrollProfiler.sidebarViewBodyCount, ChatScrollProfiler.chatViewBodyCount,
            ChatScrollProfiler.messageRowBodyCount, layoutDelta
        ))
    }

    @Test func scrollMainThreadCPUBudget() async throws {
        let (store, heavyBots, destinations) = Self.makeHeavy32BotStore()
        let activeBot = heavyBots[0]
        store.showInfo = true
        store.infoTab = .overview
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

        let targetRow = try #require(destinations[activeBot.id])
        let readyDeadline = ContinuousClock.now.advanced(by: .seconds(15))
        while !Self.ready(host, row: targetRow) || store.chatScroll.isExpanding(activeBot.id) {
            try #require(ContinuousClock.now < readyDeadline)
            try await Task.sleep(for: .milliseconds(5))
            window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
        }

        let transcriptScroll = try #require(
            Self.scrollViews(in: host).first { sv in
                sv.bounds.width > 350 && (sv.documentView?.frame.height ?? 0) > sv.contentView.bounds.height * 2
            }
        )
        let sidebarScroll = try #require(
            Self.scrollViews(in: host).first { sv in
                sv.bounds.width > 150 && sv.bounds.width <= SidebarMetrics.width.max + 40
                    && (sv.documentView?.frame.height ?? 0) > sv.contentView.bounds.height
            }
        )

        // 1. Transcript scroll (120 frames: 60 up, 60 down)
        store.chatScroll.personScrolled(activeBot.id, delta: 1)
        ChatScrollProfiler.reset()
        var y = transcriptScroll.contentView.bounds.origin.y
        let tCpu0 = Self.threadCPUMs()
        var tFrameMs: [Double] = []
        for frame in 0..<120 {
            let docH = transcriptScroll.documentView?.frame.height ?? 0
            let clipH = transcriptScroll.contentView.bounds.height
            let maxY = max(0, docH - clipH)
            let isFlipped = transcriptScroll.contentView.isFlipped
            let deltaY: CGFloat = frame < 60 ? (isFlipped ? -600 : 600) : (isFlipped ? 600 : -600)
            y = min(maxY, max(0, y + deltaY))
            let t0 = CACurrentMediaTime()
            transcriptScroll.contentView.scroll(to: NSPoint(x: 0, y: y))
            transcriptScroll.reflectScrolledClipView(transcriptScroll.contentView)
            window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
            tFrameMs.append((CACurrentMediaTime() - t0) * 1000)
            y = transcriptScroll.contentView.bounds.origin.y
        }
        let tCPU = Self.threadCPUMs() - tCpu0
        let tMsgRows = ChatScrollProfiler.messageRowBodyCount
        let tChatBody = ChatScrollProfiler.chatViewBodyCount

        // 2. Sidebar scroll (30 frames with avatar clock ticks)
        ChatScrollProfiler.reset()
        let sDocH = sidebarScroll.documentView?.frame.height ?? 0
        let sClipH = sidebarScroll.contentView.bounds.height
        let sMaxY = max(0, sDocH - sClipH)
        let sCpu0 = Self.threadCPUMs()
        var sFrameMs: [Double] = []
        for step in 0..<30 {
            let sy = sMaxY * CGFloat(step % 10) / 9.0
            let t0 = CACurrentMediaTime()
            BotAvatarClock.shared.advanceFrameForTesting(dt: 1.0 / 24.0)
            sidebarScroll.contentView.scroll(to: NSPoint(x: 0, y: sy))
            sidebarScroll.reflectScrolledClipView(sidebarScroll.contentView)
            Self.displayDirtySubtree(host)
            window.displayIfNeeded(); host.layoutSubtreeIfNeeded(); CATransaction.flush()
            sFrameMs.append((CACurrentMediaTime() - t0) * 1000)
        }
        let sCPU = Self.threadCPUMs() - sCpu0
        let sSidebarBody = ChatScrollProfiler.sidebarViewBodyCount

        let tSorted = tFrameMs.sorted()
        let sSorted = sFrameMs.sorted()
        print(String(
            format: "CPUBudget_Scroll: transcript(120f) cpu=%.2fms p50=%.2fms p95=%.2fms chatBody=%d msgRowBody=%d | sidebar(30f) cpu=%.2fms p50=%.2fms p95=%.2fms sidebarBody=%d",
            tCPU, Self.percentile(tSorted, 0.50), Self.percentile(tSorted, 0.95), tChatBody, tMsgRows,
            sCPU, Self.percentile(sSorted, 0.50), Self.percentile(sSorted, 0.95), sSidebarBody
        ))

        #expect(tChatBody == 0)
        #expect(sSidebarBody == 0)
    }
}
