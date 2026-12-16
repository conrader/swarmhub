import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
@Suite(.serialized) struct ComposerModelQuotaBarTests {
    private func makeStore() -> (AppStore, HerdrServer) {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.launchWorkEnabled = false
        return (store, store.theHerdrServer)
    }

    private func makeTemplate(
        name: String,
        harness: String,
        displayName: String,
        modelAgent: String?,
        models: [HerdrClient.Template.Model]
    ) -> HerdrClient.Template {
        HerdrClient.Template(
            name: name,
            description: nil,
            error: nil,
            runtime: .init(harness: harness, provider: nil, model: nil, displayName: displayName),
            modelAgent: modelAgent,
            models: models
        )
    }

    private func probeFrames(in host: NSView) -> [String: CGRect] {
        var frames: [String: CGRect] = [:]
        func visit(_ view: NSView) {
            if let probe = view as? ChromeProbeView, probe.probeID.hasPrefix("composer_"), !probe.isHiddenOrHasHiddenAncestor {
                let rect = probe.convert(probe.bounds, to: host)
                frames[probe.probeID] = host.isFlipped
                    ? rect
                    : CGRect(x: rect.minX, y: host.bounds.height - rect.maxY, width: rect.width, height: rect.height)
            }
            view.subviews.forEach(visit)
        }
        visit(host)
        return frames
    }

    @Test func antigravityGeminiAndClaudeGroupsProjectModelAndQuota() throws {
        let (store, server) = makeStore()
        let agyTemplate = makeTemplate(
            name: "swarmhub-antigravity",
            harness: "Antigravity CLI",
            displayName: "Gemini",
            modelAgent: "Antigravity",
            models: [
                .init(id: "gemini-4-neon-high", label: "Gemini 4 Neon (High)"),
                .init(id: "claude-sonnet-5-5-medium", label: "Claude Sonnet 5.5"),
            ]
        )

        let geminiBot = Bot(name: "Gemini Bot")
        geminiBot.backend = .herdr
        let claudeBot = Bot(name: "Agy Claude Bot")
        claudeBot.backend = .herdr
        store.bots = [geminiBot, claudeBot]

        store.setHerdrTemplate("swarmhub-antigravity", for: geminiBot)
        store.setHerdrModel("gemini-4-neon-high", for: geminiBot)
        var geminiReading = HerdrAgentReading(
            templates: [agyTemplate],
            ownTemplate: "swarmhub-antigravity",
            sharedTemplate: nil,
            ownModel: "gemini-4-neon-high",
            offered: agyTemplate.models ?? []
        )
        geminiReading.catalogServer = server
        store.herdrAgentReadings[geminiBot.id] = geminiReading

        store.setHerdrTemplate("swarmhub-antigravity", for: claudeBot)
        store.setHerdrModel("claude-sonnet-5-5-medium", for: claudeBot)
        var claudeReading = HerdrAgentReading(
            templates: [agyTemplate],
            ownTemplate: "swarmhub-antigravity",
            sharedTemplate: nil,
            ownModel: "claude-sonnet-5-5-medium",
            offered: agyTemplate.models ?? []
        )
        claudeReading.catalogServer = server
        store.herdrAgentReadings[claudeBot.id] = claudeReading

        let rows = AIQuota.rows([
            AIQuota(
                provider: "Antigravity Gemini",
                primary: .init(usedPercent: 22, windowMins: 300, resetsAt: 1_796_377_409),
                secondary: .init(usedPercent: 36, windowMins: 10_080, resetsAt: 1_796_714_527),
                updatedMs: 100
            ),
            AIQuota(
                provider: "Antigravity Claude and GPT",
                primary: .init(usedPercent: 1, windowMins: 300),
                secondary: .init(usedPercent: 4, windowMins: 10_080),
                updatedMs: 100
            ),
        ], server: server, core: "core")

        let geminiProjection = ComposerModelQuotaProjection.resolve(store: store, bot: geminiBot, serverQuotas: rows)
        #expect(geminiProjection.model.label == "Gemini 4 Neon (High)")
        #expect(geminiProjection.model.canSwitch)
        guard case .available(let geminiQuota) = geminiProjection.quota else {
            Issue.record("Expected available Antigravity Gemini quota, got \(geminiProjection.quota)")
            return
        }
        #expect(geminiQuota.provider == "Antigravity Gemini")
        #expect(geminiQuota.windowName == "Weekly")
        #expect(geminiQuota.usedPercent == 36)
        #expect(geminiQuota.remainingPercent == 64)
        #expect(geminiQuota.severity == .normal)
        #expect(geminiQuota.widePercentText == "36% used")
        #expect(geminiQuota.compactPercentText == "36%")
        #expect(!geminiQuota.showsWarningIcon)
        #expect(geminiQuota.secondaryWindow?.name == "5-hour")
        #expect(geminiQuota.secondaryWindow?.usedPercent == 22)
        let tip = geminiQuota.tooltip(locale: Locale(identifier: "en_US_POSIX"), timeZone: TimeZone(secondsFromGMT: 0)!)
        #expect(tip.contains("Antigravity Gemini · \(server.name)"))
        #expect(tip.contains("Weekly: 36% used (64% left)"))
        #expect(tip.contains("Resets "))
        #expect(tip.contains("5-hour: 22% used (78% left)"))
        #expect(tip.contains("Click for all AI usage limits"))

        let claudeProjection = ComposerModelQuotaProjection.resolve(store: store, bot: claudeBot, serverQuotas: rows)
        #expect(claudeProjection.model.label == "Claude Sonnet 5.5")
        guard case .available(let agyClaudeQuota) = claudeProjection.quota else {
            Issue.record("Expected available Antigravity Claude and GPT quota, got \(claudeProjection.quota)")
            return
        }
        #expect(agyClaudeQuota.provider == "Antigravity Claude and GPT")
        #expect(agyClaudeQuota.usedPercent == 4)
        #expect(agyClaudeQuota.remainingPercent == 96)
    }

    @Test func codexAndClaudeCodeProjectLiveSessionModelsAndQuotas() throws {
        let (store, server) = makeStore()

        let codexTemplate = makeTemplate(
            name: "swarmhub-codex",
            harness: "Codex",
            displayName: "Codex",
            modelAgent: "Codex",
            models: [.init(id: "gpt-6.2-sol", label: "GPT-6.2 Sol")]
        )
        let claudeTemplate = makeTemplate(
            name: "swarmhub-claude",
            harness: "Claude Code",
            displayName: "Claude",
            modelAgent: "Claude",
            models: [.init(id: "claude-opus-5-5", label: "Claude Opus 5.5")]
        )

        let codexBot = Bot(name: "Codex Bot")
        codexBot.backend = .herdr
        let claudeBot = Bot(name: "Claude Bot")
        claudeBot.backend = .herdr
        store.bots = [codexBot, claudeBot]

        // Codex live session with codexSessionModel
        let codexAgent = HerdrClient.Agent(
            address: "t-codex",
            name: codexBot.herdrAgentName,
            state: "live",
            createdMs: 1000,
            template: "swarmhub-codex",
            status: nil,
            codexSessionModel: "gpt-6.2-sol"
        )
        store.setHerdrTemplate("swarmhub-codex", for: codexBot)
        store.herdrAgentPresence[codexBot.id] = HerdrAgentPresence(server: server, agent: codexAgent, program: "Codex")
        var codexReading = HerdrAgentReading(
            templates: [codexTemplate, claudeTemplate],
            ownTemplate: "swarmhub-codex",
            sharedTemplate: nil,
            ownModel: "gpt-6.2-sol",
            offered: codexTemplate.models ?? [],
            agent: codexAgent
        )
        codexReading.catalogServer = server
        store.herdrAgentReadings[codexBot.id] = codexReading

        // Claude Code live session with recorded model
        let claudeAgent = HerdrClient.Agent(
            address: "t-claude",
            name: claudeBot.herdrAgentName,
            state: "live",
            createdMs: 2000,
            template: "swarmhub-claude",
            status: nil
        )
        store.setHerdrTemplate("swarmhub-claude", for: claudeBot)
        store.herdrAgentPresence[claudeBot.id] = HerdrAgentPresence(server: server, agent: claudeAgent, program: "Claude")
        var claudeReading = HerdrAgentReading(
            templates: [codexTemplate, claudeTemplate],
            ownTemplate: "swarmhub-claude",
            sharedTemplate: nil,
            ownModel: "claude-opus-5-5",
            offered: claudeTemplate.models ?? [],
            agent: claudeAgent
        )
        claudeReading.running = .model(id: "claude-opus-5-5", label: "Claude Opus 5.5")
        claudeReading.catalogServer = server
        store.herdrAgentReadings[claudeBot.id] = claudeReading

        let rows = AIQuota.rows([
            AIQuota(
                provider: "Codex",
                accountId: "acct-codex",
                plan: "prolite",
                primary: .init(usedPercent: 18, windowMins: 300),
                secondary: .init(usedPercent: 88, windowMins: 10_080, resetsAt: 1_796_400_000),
                updatedMs: 200
            ),
            AIQuota(
                provider: "Claude",
                accountId: "7699d417",
                plan: "Ultra",
                primary: .init(usedPercent: 24, windowMins: 300, resetsAt: 1_796_100_000),
                secondary: .init(usedPercent: 48, windowMins: 10_080, resetsAt: 1_796_590_800),
                updatedMs: 200
            ),
        ], server: server, core: "core")

        let codexProjection = ComposerModelQuotaProjection.resolve(store: store, bot: codexBot, serverQuotas: rows)
        #expect(codexProjection.model.label == "gpt-6.2-sol")
        guard case .available(let codexQuota) = codexProjection.quota else {
            Issue.record("Expected Codex quota, got \(codexProjection.quota)")
            return
        }
        #expect(codexQuota.provider == "Codex")
        #expect(codexQuota.planLabel == "Pro Lite")
        #expect(codexQuota.accountID == "acct-codex")
        #expect(codexQuota.usedPercent == 88)
        #expect(codexQuota.remainingPercent == 12)
        #expect(codexQuota.severity == .warning)
        #expect(codexQuota.isElevated)
        #expect(!codexQuota.showsWarningIcon)
        #expect(codexQuota.tooltip(locale: Locale(identifier: "en_US_POSIX"), timeZone: TimeZone(secondsFromGMT: 0)!)
            .contains("Codex (Pro Lite) · \(server.name) · acct-codex"))

        let claudeProjection = ComposerModelQuotaProjection.resolve(store: store, bot: claudeBot, serverQuotas: rows)
        #expect(claudeProjection.model.label == "Claude Opus 5.5")
        guard case .available(let claudeQuota) = claudeProjection.quota else {
            Issue.record("Expected Claude quota, got \(claudeProjection.quota)")
            return
        }
        #expect(claudeQuota.provider == "Claude")
        #expect(claudeQuota.planLabel == "Ultra")
        #expect(claudeQuota.sourceLabel == "\(server.name) · 7699d417")
        #expect(claudeQuota.usedPercent == 48)
        #expect(claudeQuota.remainingPercent == 52)
        #expect(claudeQuota.severity == .normal)
    }

    @Test func multiAccountProjectionScopesManagedAccountsAndOrdersPopover() throws {
        let (store, server) = makeStore()
        let botA = Bot(name: "Codex Account A")
        botA.backend = .herdr
        let botB = Bot(name: "Codex Account B")
        botB.backend = .herdr
        let botAlternating = Bot(name: "Codex Default")
        botAlternating.backend = .herdr
        store.bots = [botA, botB, botAlternating]

        store.setHerdrTemplate("swarmhub-codex-111111aaaaaa", for: botA)
        store.setHerdrTemplate("swarmhub-codex-222222bbbbbb", for: botB)
        store.setHerdrTemplate("swarmhub-codex", for: botAlternating)

        let rows = AIQuota.rows([
            AIQuota(
                provider: "Codex",
                template: "swarmhub-codex-111111aaaaaa",
                managedAccountId: "111111aaaaaa",
                plan: "pro",
                secondary: .init(usedPercent: 18, windowMins: 10_080),
                updatedMs: 100
            ),
            AIQuota(
                provider: "Codex",
                template: "swarmhub-codex-222222bbbbbb",
                managedAccountId: "222222bbbbbb",
                plan: "plus",
                secondary: .init(usedPercent: 96, windowMins: 10_080),
                updatedMs: 200
            ),
            AIQuota(
                provider: "Codex",
                accountId: "stale-exhausted",
                secondary: .init(usedPercent: 100, windowMins: 10_080),
                updatedMs: 10
            ),
            AIQuota(
                provider: "Codex",
                accountId: "fresh-active",
                secondary: .init(usedPercent: 25, windowMins: 10_080),
                updatedMs: 300
            ),
        ], server: server, core: "core")

        let projA = ComposerModelQuotaProjection.resolve(store: store, bot: botA, serverQuotas: rows)
        guard case .available(let quotaA) = projA.quota else {
            Issue.record("Expected managed account A quota, got \(projA.quota)")
            return
        }
        #expect(quotaA.accountID == "111111aaaaaa")
        #expect(quotaA.sourceLabel == "\(server.name) · 111111aaaaaa")
        #expect(quotaA.usedPercent == 18 && quotaA.remainingPercent == 82 && quotaA.severity == .normal)

        let projB = ComposerModelQuotaProjection.resolve(store: store, bot: botB, serverQuotas: rows)
        guard case .available(let quotaB) = projB.quota else {
            Issue.record("Expected managed account B quota, got \(projB.quota)")
            return
        }
        #expect(quotaB.accountID == "222222bbbbbb")
        #expect(quotaB.sourceLabel == "\(server.name) · 222222bbbbbb")
        #expect(quotaB.usedPercent == 96 && quotaB.remainingPercent == 4 && quotaB.severity == .critical)
        #expect(quotaB.showsWarningIcon)

        let projAlt = ComposerModelQuotaProjection.resolve(store: store, bot: botAlternating, serverQuotas: rows)
        guard case .available(let quotaAlt) = projAlt.quota else {
            Issue.record("Expected alternating Codex quota, got \(projAlt.quota)")
            return
        }
        #expect(quotaAlt.accountID == "fresh-active")
        #expect(quotaAlt.usedPercent == 25 && quotaAlt.remainingPercent == 75)

        // Popover places the bot's matched row first without dropping any sibling rows.
        let ordered = ComposerModelQuotaProjection.orderedPopoverQuotas(selected: projB.matchedRow, all: rows)
        #expect(ordered.count == rows.count)
        #expect(ordered.first?.quota.managedAccountId == "222222bbbbbb")
    }

    @Test func severityThresholdsExhaustedStateAndShortWindowBottleneck() throws {
        let server = HerdrServer(id: "s1", name: "Studio", kind: .local, address: "")

        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 0) == .normal)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 79) == .normal)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 80) == .warning)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 94) == .warning)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 95) == .critical)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 99) == .critical)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 100) == .exhausted)
        #expect(ComposerModelQuotaProjection.Severity(usedPercent: 115) == .exhausted)

        // Exhausted 5-hour short window must surface over a healthy weekly window.
        let bottleneckQuota = AIQuota(
            provider: "Claude",
            primary: .init(usedPercent: 100, windowMins: 300, resetsAt: 1_796_100_000),
            secondary: .init(usedPercent: 20, windowMins: 10_080, resetsAt: 1_796_590_800),
            updatedMs: 500
        )
        let bottleneckRow = try #require(AIQuota.rows([bottleneckQuota], server: server, core: "core").first)
        let projection = ComposerModelQuotaProjection.project(
            reading: nil,
            presence: nil,
            ownModel: "claude-opus-5-5",
            ownTemplate: "swarmhub-claude",
            sidebarProgram: "Claude",
            quotaContext: .init(serverID: server.id, program: "Claude", harness: nil, template: "swarmhub-claude", modelID: "claude-opus-5-5", modelLabel: nil),
            serverName: server.name,
            serverQuotas: [bottleneckRow],
            matchedRow: bottleneckRow
        )

        guard case .available(let reading) = projection.quota else {
            Issue.record("Expected exhausted short-window quota, got \(projection.quota)")
            return
        }
        #expect(reading.windowName == "5-hour")
        #expect(reading.usedPercent == 100)
        #expect(reading.remainingPercent == 0)
        #expect(reading.severity == .exhausted)
        #expect(reading.widePercentText == "100% · Limit")
        #expect(reading.compactPercentText == "100%")
        #expect(reading.showsWarningIcon)
        #expect(reading.secondaryWindow?.name == "Weekly")
        #expect(reading.secondaryWindow?.usedPercent == 20)
        let tip = reading.tooltip(locale: Locale(identifier: "en_US_POSIX"), timeZone: TimeZone(secondsFromGMT: 0)!)
        #expect(tip.contains("5-hour: 100% used (0% left)"))
        #expect(tip.contains("Weekly: 20% used (80% left)"))
        #expect(reading.accessibilityValue.contains("limit reached"))
    }

    @Test func missingLoadingUnmeteredPendingSwitchAndZeroBroadcastTransition() throws {
        let (store, server) = makeStore()
        let bot = Bot(name: "Antigravity Bot")
        bot.backend = .herdr
        store.bots = [bot]
        store.setHerdrTemplate("swarmhub-antigravity", for: bot)
        store.setHerdrModel("gemini-4-neon-high", for: bot)

        // 1. Before any quota snapshot arrives -> .loading ("Quota —")
        let loading = ComposerModelQuotaProjection.resolve(store: store, bot: bot, serverQuotas: nil)
        #expect(loading.quota == .loading(serverName: server.name))
        #expect(loading.quota.placeholderText == "Quota —")
        #expect(loading.quota.compactPlaceholderText == "—")
        #expect(loading.quota.tooltip().contains("Waiting for AI usage limits from \(server.name)"))

        // 2. Server responded with only Codex (unrelated provider) -> .unavailable, never cross-matches
        let codexOnly = AIQuota.rows([
            AIQuota(provider: "Codex", secondary: .init(usedPercent: 90, windowMins: 10_080), updatedMs: 10)
        ], server: server, core: "core")
        let wrongProvider = ComposerModelQuotaProjection.resolve(store: store, bot: bot, serverQuotas: codexOnly)
        guard case .unavailable(let reason) = wrongProvider.quota else {
            Issue.record("Expected unavailable when only unrelated provider exists, got \(wrongProvider.quota)")
            return
        }
        #expect(reason.contains(server.name))
        #expect(wrongProvider.quota.tooltip(hasOtherQuotas: true).contains("Click for all AI usage limits"))

        // 3. Matched row with nil windows degrades gracefully to .unavailable
        let emptyWindowRow = AIQuota.rows([
            AIQuota(provider: "Antigravity Gemini", updatedMs: 20)
        ], server: server, core: "core")
        let emptyWindow = ComposerModelQuotaProjection.resolve(store: store, bot: bot, serverQuotas: emptyWindowRow)
        guard case .unavailable(let emptyReason) = emptyWindow.quota else {
            Issue.record("Expected unavailable when matched row has no windows, got \(emptyWindow.quota)")
            return
        }
        #expect(emptyReason.contains("Antigravity Gemini"))

        // 4. Quota arrives in store without firing monolithic AppStore.objectWillChange
        var storeBroadcasts = 0
        let cancellable = store.objectWillChange.sink { _ in storeBroadcasts += 1 }
        defer { cancellable.cancel() }

        let liveRows = AIQuota.rows([
            AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 42, windowMins: 10_080), updatedMs: 30)
        ], server: server, core: "core")
        store.herdrAIQuotas[server.id] = liveRows
        #expect(storeBroadcasts == 0)

        let live = ComposerModelQuotaProjection.resolve(
            store: store,
            bot: bot,
            serverQuotas: store.herdrPolling.quotas.quotasByServer[server.id]
        )
        guard case .available(let liveReading) = live.quota else {
            Issue.record("Expected immediate live quota after store snapshot update, got \(live.quota)")
            return
        }
        #expect(liveReading.usedPercent == 42 && liveReading.remainingPercent == 58)

        // 5. OpenCode degrades immediately to unmetered even before serverQuotas arrives
        let openCodeBot = Bot(name: "OpenCode Bot")
        openCodeBot.backend = .herdr
        store.bots.append(openCodeBot)
        store.setHerdrTemplate("opencode-claude", for: openCodeBot)
        let openCode = ComposerModelQuotaProjection.resolve(store: store, bot: openCodeBot, serverQuotas: nil)
        #expect(openCode.quota == .unavailable(reason: "OpenCode does not report usage limits."))

        // 6. Pending model switch projects both current model and next-turn target
        let claudeTemplate = makeTemplate(
            name: "swarmhub-claude",
            harness: "Claude Code",
            displayName: "Claude",
            modelAgent: "Claude",
            models: [
                .init(id: "claude-sonnet-5-5", label: "Claude Sonnet 5.5"),
                .init(id: "claude-opus-5-5", label: "Claude Opus 5.5"),
            ]
        )
        let agent = HerdrClient.Agent(
            address: "t-switch",
            name: bot.herdrAgentName,
            state: "live",
            createdMs: 5000,
            template: "swarmhub-claude",
            status: nil
        )
        var switchReading = HerdrAgentReading(
            templates: [claudeTemplate],
            ownTemplate: "swarmhub-claude",
            sharedTemplate: nil,
            ownModel: "claude-opus-5-5",
            offered: claudeTemplate.models ?? [],
            agent: agent
        )
        switchReading.running = .model(id: "claude-sonnet-5-5", label: "Claude Sonnet 5.5")
        let switchProjection = ComposerModelQuotaProjection.project(
            reading: switchReading,
            presence: HerdrAgentPresence(server: server, agent: agent, program: "Claude"),
            ownModel: "claude-opus-5-5",
            ownTemplate: "swarmhub-claude",
            sidebarProgram: "Sonnet",
            quotaContext: nil,
            serverName: server.name,
            serverQuotas: nil,
            matchedRow: nil
        )
        #expect(switchProjection.model.label == "Claude Sonnet 5.5")
        #expect(switchProjection.model.pendingLabel == "Claude Opus 5.5")
        #expect(switchProjection.model.helpText.contains("Next turn: Claude Opus 5.5"))
        #expect(switchProjection.model.accessibilityValue == "Claude Sonnet 5.5, next turn Claude Opus 5.5")

        // 7. Sample bot projects its sample model label and clean unavailable quota
        let sampleProjection = ComposerModelQuotaProjection.project(
            sampleModelLabel: "Sample Model A",
            isHerdr: false,
            isDemo: true,
            reading: nil,
            presence: nil,
            ownModel: "",
            ownTemplate: nil,
            sidebarProgram: nil,
            quotaContext: nil,
            serverName: server.name,
            serverQuotas: nil,
            matchedRow: nil
        )
        #expect(sampleProjection.model.label == "Sample Model A")
        #expect(sampleProjection.model.canSwitch)
        #expect(sampleProjection.quota == .unavailable(reason: "Usage limits are not reported for this bot."))
    }

    @Test func permanentStatusBarFitsNarrowWidthWithoutOverlapOrHeightJump() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        let server = store.theHerdrServer

        let bot = Bot(name: "Composer Bar Bot")
        bot.backend = .herdr
        store.bots = [bot]
        store.setHerdrTemplate("swarmhub-antigravity", for: bot)
        store.setHerdrModel("gemini-4-neon-high", for: bot)
        let agyTemplate = makeTemplate(
            name: "swarmhub-antigravity",
            harness: "Antigravity CLI",
            displayName: "Gemini",
            modelAgent: "Antigravity",
            models: [.init(id: "gemini-4-neon-high", label: "Gemini 4 Neon (High)")]
        )
        var reading = HerdrAgentReading(
            templates: [agyTemplate],
            ownTemplate: "swarmhub-antigravity",
            sharedTemplate: nil,
            ownModel: "gemini-4-neon-high",
            offered: agyTemplate.models ?? []
        )
        reading.catalogServer = server
        store.herdrAgentReadings[bot.id] = reading

        let view = ComposerView(
            text: .constant(""),
            attachments: .constant([]),
            isStreaming: false,
            send: {},
            stop: {},
            statusBar: AnyView(ComposerModelQuotaBar(store: store, bot: bot))
        )

        // Narrow window (320pt): status bar must sit cleanly below input/attach/send without overlap or jump.
        try await withMountedBlock(view, fixture: fixture, size: .init(width: 320, height: 220)) { host in
            _ = try await mountedText(host)
            let loadingFrames = probeFrames(in: host)
            let input = try #require(loadingFrames["composer_input"])
            let attach = try #require(loadingFrames["composer_attach"])
            let send = try #require(loadingFrames["composer_send"])
            let barLoading = try #require(loadingFrames["composer_status_bar"])

            #expect(attach.maxX < input.minX && input.maxX < send.minX)
            #expect(barLoading.minY >= input.maxY)
            #expect(barLoading.minY >= send.maxY)
            #expect(barLoading.minX >= 10 && barLoading.maxX <= 310)
            #expect(abs(barLoading.height - ComposerMetrics.statusBarHeight) < 1.0)

            // Transition from loading ("Quota —") to live quota (36%) and exhausted (100%): zero height jump!
            store.herdrAIQuotas[server.id] = AIQuota.rows([
                AIQuota(
                    provider: "Antigravity Gemini",
                    secondary: .init(usedPercent: 36, windowMins: 10_080),
                    updatedMs: 100
                )
            ], server: server, core: "core")
            try await Task.sleep(for: .milliseconds(80))
            host.layoutSubtreeIfNeeded()
            let liveFrames = probeFrames(in: host)
            let barLive = try #require(liveFrames["composer_status_bar"])
            #expect(abs(barLive.height - barLoading.height) < 0.5)
            #expect(abs(barLive.minY - barLoading.minY) < 0.5)

            store.herdrAIQuotas[server.id] = AIQuota.rows([
                AIQuota(
                    provider: "Antigravity Gemini",
                    secondary: .init(usedPercent: 100, windowMins: 10_080),
                    updatedMs: 200
                )
            ], server: server, core: "core")
            try await Task.sleep(for: .milliseconds(80))
            host.layoutSubtreeIfNeeded()
            let exhaustedFrames = probeFrames(in: host)
            let barExhausted = try #require(exhaustedFrames["composer_status_bar"])
            #expect(abs(barExhausted.height - barLoading.height) < 0.5)
            #expect(abs(barExhausted.minY - barLoading.minY) < 0.5)
        }
    }
}
