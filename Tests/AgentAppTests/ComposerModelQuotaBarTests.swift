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

    private func accessibilityElement(_ id: String, in root: AnyObject) -> AnyObject? {
        var visited = Set<ObjectIdentifier>()
        func visit(_ node: AnyObject) -> AnyObject? {
            guard visited.insert(ObjectIdentifier(node)).inserted else { return nil }
            if (node as? ChromeProbeView) != nil { return nil }
            if node.accessibilityIdentifier?() == id { return node }
            for child in node.accessibilityChildren?() ?? [] {
                if let match = visit(child as AnyObject) { return match }
            }
            if let view = node as? NSView {
                for sub in view.subviews {
                    if let match = visit(sub) { return match }
                }
            }
            return nil
        }
        return visit(root)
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
        #expect(codexProjection.model.label == "GPT-6.2 Sol")
        #expect(codexProjection.model.pendingLabel == nil)

        // Codex live session model falls back to activeReading.model when offered list omits it,
        // and to raw ID only when no label exists anywhere.
        var modelOnlyReading = HerdrAgentReading(
            templates: [codexTemplate],
            ownTemplate: "swarmhub-codex",
            sharedTemplate: nil,
            ownModel: "gpt-6.2-sol",
            offered: [],
            agent: codexAgent
        )
        modelOnlyReading.model = .init(id: "gpt-6.2-sol", label: "GPT-6.2 Sol")
        let modelFallbackProjection = ComposerModelQuotaProjection.project(
            reading: modelOnlyReading,
            presence: store.herdrAgentPresence[codexBot.id],
            ownModel: "gpt-6.2-sol",
            ownTemplate: "swarmhub-codex",
            sidebarProgram: "Codex",
            quotaContext: nil,
            serverName: server.name,
            serverQuotas: rows,
            matchedRow: nil
        )
        #expect(modelFallbackProjection.model.label == "GPT-6.2 Sol")

        let unknownCodexAgent = HerdrClient.Agent(
            address: "t-codex-unknown",
            name: codexBot.herdrAgentName,
            state: "live",
            createdMs: 1500,
            template: "swarmhub-codex",
            status: nil,
            codexSessionModel: "gpt-9.9-experimental"
        )
        let unknownCodexReading = HerdrAgentReading(
            templates: [codexTemplate],
            ownTemplate: "swarmhub-codex",
            sharedTemplate: nil,
            ownModel: "gpt-6.2-sol",
            offered: codexTemplate.models ?? [],
            agent: unknownCodexAgent
        )
        let unknownCodexProjection = ComposerModelQuotaProjection.project(
            reading: unknownCodexReading,
            presence: HerdrAgentPresence(server: server, agent: unknownCodexAgent, program: "Codex"),
            ownModel: "gpt-6.2-sol",
            ownTemplate: "swarmhub-codex",
            sidebarProgram: "Codex",
            quotaContext: nil,
            serverName: server.name,
            serverQuotas: rows,
            matchedRow: nil
        )
        #expect(unknownCodexProjection.model.label == "gpt-9.9-experimental")
        #expect(unknownCodexProjection.model.pendingLabel == "GPT-6.2 Sol")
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

        // 7. Sample bot projects its sample model label, gated canSwitch/tooltip, and clean unavailable quota
        let sampleProjection = ComposerModelQuotaProjection.project(
            sampleModelLabel: "Sample Model A",
            hasSampleProfile: true,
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
        #expect(sampleProjection.model.helpText == "Sample Model A — Click to switch model")
        #expect(sampleProjection.quota == .unavailable(reason: "Usage limits are not reported for this bot."))

        let sampleWithoutProfile = ComposerModelQuotaProjection.project(
            sampleModelLabel: "Sample Model A",
            hasSampleProfile: false,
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
        #expect(!sampleWithoutProfile.model.canSwitch)
        #expect(sampleWithoutProfile.model.helpText == "Sample Model A")

        let archivedSample = ComposerModelQuotaProjection.project(
            sampleModelLabel: "Sample Model A",
            hasSampleProfile: true,
            isHerdr: false,
            isDemo: true,
            isReadOnlyArchive: true,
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
        #expect(!archivedSample.model.canSwitch)
        #expect(archivedSample.model.helpText == "Sample Model A")

        let archivedHerdr = ComposerModelQuotaProjection.project(
            isHerdr: true,
            isReadOnlyArchive: true,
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
        #expect(!archivedHerdr.model.canSwitch)
        #expect(!archivedHerdr.model.helpText.contains("Click to switch model"))

        let nonHerdrStatic = ComposerModelQuotaProjection.project(
            isHerdr: false,
            reading: nil,
            presence: nil,
            ownModel: "custom-model",
            ownTemplate: nil,
            sidebarProgram: nil,
            quotaContext: nil,
            serverName: server.name,
            serverQuotas: nil,
            matchedRow: nil
        )
        #expect(!nonHerdrStatic.model.canSwitch)
        #expect(nonHerdrStatic.model.helpText == "custom-model")
    }

    /// #todo-6698: the new look dropped both readings from the message box. They stay beside the model for every metered AI.
    @Test func messageBoxKeepsQuotaAndServerLoadBesideTheModel() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        let server = store.theHerdrServer
        store.herdrAIQuotas[server.id] = AIQuota.rows([
            AIQuota(provider: "Claude", secondary: .init(usedPercent: 48, windowMins: 10_080), updatedMs: 100),
            AIQuota(provider: "Codex", secondary: .init(usedPercent: 88, windowMins: 10_080), updatedMs: 100),
            AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 36, windowMins: 10_080), updatedMs: 100),
        ], server: server, core: "core")
        store.herdrPolling.serverLoad(for: server).record(.init(oneMinuteLoadAverage: 2.5))

        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let originalEnhanced = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(originalEnhanced ?? false, forAttribute: enhanced) }

        let cases: [(template: HerdrClient.Template, quota: String)] = [
            (makeTemplate(name: "swarmhub-claude", harness: "Claude Code", displayName: "Claude", modelAgent: "Claude",
                          models: [.init(id: "claude-opus-5-5", label: "Claude Opus 5.5")]),
             "Claude, Weekly, 48% used, 52% left"),
            (makeTemplate(name: "swarmhub-codex", harness: "Codex", displayName: "Codex", modelAgent: "Codex",
                          models: [.init(id: "gpt-6.2-sol", label: "GPT-6.2 Sol")]),
             "Codex, Weekly, 88% used, 12% left"),
            (makeTemplate(name: "swarmhub-antigravity", harness: "Antigravity CLI", displayName: "Gemini", modelAgent: "Antigravity",
                          models: [.init(id: "gemini-4-neon-high", label: "Gemini 4 Neon (High)")]),
             "Antigravity Gemini, Weekly, 36% used, 64% left"),
        ]
        for (template, quotaValue) in cases {
            let model = try #require(template.models?.first)
            let bot = Bot(name: template.name, backend: .herdr)
            store.bots = [bot]
            store.setHerdrTemplate(template.name, for: bot)
            store.setHerdrModel(model.id, for: bot)
            var reading = HerdrAgentReading(templates: [template], ownTemplate: template.name, sharedTemplate: nil,
                                            ownModel: model.id, offered: template.models ?? [])
            reading.catalogServer = server
            store.herdrAgentReadings[bot.id] = reading

            let view = ComposerView(
                text: .constant(""), attachments: .constant([]), isStreaming: false, send: {}, stop: {},
                statusBar: AnyView(ComposerModelQuotaBar(store: store, bot: bot))
            ).environment(\.locale, Locale(identifier: "en_US"))
            for width in [320.0, 520.0] {
                try await withMountedBlock(view, fixture: fixture, size: .init(width: width, height: 220)) { host in
                    _ = try await mountedText(host) // Lets the layout settle.
                    let quota = try #require(accessibilityElement("composer.quota", in: host), "No quota for \(template.name) at \(width)")
                    #expect((quota.accessibilityValue?() as String?) == quotaValue)
                    let load = try #require(accessibilityElement("composer.serverLoad", in: host), "No load for \(template.name) at \(width)")
                    #expect((load.accessibilityValue?() as String?) == "2.50")

                    let frames = probeFrames(in: host)
                    let bar = try #require(frames["composer_status_bar"])
                    let modelFrame = try #require(frames["composer_model"])
                    let loadFrame = try #require(frames["composer_server_load"])
                    let quotaFrame = try #require(frames["composer_quota"])
                    #expect(modelFrame.maxX < loadFrame.minX && loadFrame.maxX < quotaFrame.minX)
                    #expect(bar.contains(loadFrame) && bar.contains(quotaFrame))
                    #expect(abs(bar.height - ComposerMetrics.statusBarHeight) < 1.0)
                }
            }
        }
    }

    @Test func composerLoadFollowsWorkspaceAndServerChangesWithMultilineDraft() async throws {
        let fixture = ServerFixture { request in
            guard let url = request.url, url.path == "/api/workspace", let host = url.host else { return (404, [:]) }
            var body: [String: Any] = [
                "agents": [], "templates": [], "helper_session_parents": [], "archived_helper_parents": []
            ]
            switch MockHTTPProtocol.recorded(host).filter({ $0.url?.path == url.path }).count {
            case 1: body["server_load"] = ["one_minute_load_average": 0.0]
            case 2: body["server_load"] = ["one_minute_load_average": 12.75]
            case 3: break // Older bridge with no telemetry.
            case 4: body["server_load"] = ["one_minute_load_average": 1.5]
            default: return (503, [:])
            }
            return (200, body)
        }
        let store = fixture.store
        store.launchWorkEnabled = false
        let server = fixture.server
        let other = HerdrServer(id: "other", name: "Studio", kind: .address, address: "http://studio.test")
        store.saveHerdrServers([server, other])
        store.herdrPolling.serverLoad(for: other).record(.init(oneMinuteLoadAverage: 4.25))
        let bot = Bot(name: "Composer", backend: .herdr)
        store.bots = [bot]
        let view = ComposerView(
            text: .constant("First line\nSecond line\nThird line"), attachments: .constant([]),
            isStreaming: false, send: {}, stop: {},
            statusBar: AnyView(ComposerModelQuotaBar(store: store, bot: bot))
        ).environment(\.locale, Locale(identifier: "en_US"))

        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let originalEnhanced = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(originalEnhanced ?? false, forAttribute: enhanced) }

        try await withMountedBlock(view, fixture: fixture, size: .init(width: 320, height: 240)) { host in
            @MainActor func checkLoad(_ value: String, on server: HerdrServer) async throws {
                let text = try await mountedText(host)
                let load = try #require(accessibilityElement("composer.serverLoad", in: host))
                #expect(load.accessibilityLabel?() == "One-minute load average for \(server.name)")
                #expect((load.accessibilityValue?() as String?) == value, "Rendered: \(text)")
                let frames = probeFrames(in: host)
                let input = try #require(frames["composer_input"])
                let bar = try #require(frames["composer_status_bar"])
                let model = try #require(frames["composer_model"])
                let reading = try #require(frames["composer_server_load"])
                let quota = try #require(frames["composer_quota"])
                #expect(input.height > ComposerMetrics.minInput && input.maxY <= bar.minY)
                #expect(model.maxX < reading.minX && reading.maxX < quota.minX)
                #expect(bar.contains(reading) && bar.contains(quota))
            }

            try await checkLoad("Loading", on: server)
            for value in ["0.00", "12.75", "Unavailable", "1.50", "Unavailable"] {
                await store.refreshHerdrHelpers(on: server.id)
                try await checkLoad(value, on: server)
            }
            #expect(!fixture.paths.contains("/api/server-load"))

            store.setHerdrServer(other.id, for: bot)
            try await checkLoad("4.25", on: other)
            var replacement = other
            replacement.address = "http://replacement.test"
            store.saveHerdrServers([server, replacement])
            try await checkLoad("Loading", on: replacement)
            store.herdrPolling.serverLoad(for: replacement).record(.init(oneMinuteLoadAverage: 2.5))
            try await checkLoad("2.50", on: replacement)
        }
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

        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let originalEnhanced = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(originalEnhanced ?? false, forAttribute: enhanced) }

        // Narrow window (320pt): status bar must sit cleanly below input/attach/send without overlap or jump,
        // and quotaControl must compact via ViewThatFits before truncating modelControl.
        try await withMountedBlock(view, fixture: fixture, size: .init(width: 320, height: 220)) { host in
            let loadingText = try await mountedText(host)
            let loadingFrames = probeFrames(in: host)
            #expect(loadingText.contains("Gemini 4 Neon (High)"), "Expected full model label in loading state, got: \(loadingText)")
            #expect(!loadingText.contains("36%") && !loadingText.contains("100%"))
            let loadingQuota = try #require(accessibilityElement("composer.quota", in: host))
            #expect((loadingQuota.accessibilityValue?() as String?) == "Loading")

            let input = try #require(loadingFrames["composer_input"])
            let attach = try #require(loadingFrames["composer_attach"])
            let send = try #require(loadingFrames["composer_send"])
            let barLoading = try #require(loadingFrames["composer_status_bar"])
            let modelLoading = try #require(loadingFrames["composer_model"])
            let quotaLoading = try #require(loadingFrames["composer_quota"])

            #expect(attach.maxX < input.minX && input.maxX < send.minX)
            #expect(barLoading.minY >= input.maxY)
            #expect(barLoading.minY >= send.maxY)
            #expect(barLoading.minX >= 10 && barLoading.maxX <= 310)
            #expect(abs(barLoading.height - ComposerMetrics.statusBarHeight) < 1.0)
            #expect(modelLoading.maxX < quotaLoading.minX)
            #expect(quotaLoading.width >= 40)

            // Transition from loading ("Quota —") to live quota (36%) and exhausted (100%): zero height jump!
            store.herdrAIQuotas[server.id] = AIQuota.rows([
                AIQuota(
                    provider: "Antigravity Gemini",
                    secondary: .init(usedPercent: 36, windowMins: 10_080),
                    updatedMs: 100
                )
            ], server: server, core: "core")
            store.herdrPolling.serverLoad(for: server).record(.init(oneMinuteLoadAverage: 12.75))
            let liveText = try await mountedText(host)
            let liveFrames = probeFrames(in: host)
            #expect(!liveText.contains("Quota"), "Expected Quota placeholder to clear after 36% snapshot, got: \(liveText)")
            #expect(liveText.contains("36%"), "Expected 36% quota text after snapshot, got: \(liveText)")
            #expect(liveText.contains("Gemini 4 Neon (High)"), "Expected model label not truncated while quota compacts, got: \(liveText)")
            let liveQuota = try #require(accessibilityElement("composer.quota", in: host))
            #expect((liveQuota.accessibilityValue?() as String?) == "Antigravity Gemini, Weekly, 36% used, 64% left")

            let barLive = try #require(liveFrames["composer_status_bar"])
            let modelLive = try #require(liveFrames["composer_model"])
            let quotaLive = try #require(liveFrames["composer_quota"])
            #expect(abs(barLive.height - barLoading.height) < 0.5)
            #expect(abs(barLive.minY - barLoading.minY) < 0.5)
            #expect(modelLive.maxX < quotaLive.minX)
            #expect(abs(modelLive.width - modelLoading.width) < 1.0)

            store.herdrAIQuotas[server.id] = AIQuota.rows([
                AIQuota(
                    provider: "Antigravity Gemini",
                    secondary: .init(usedPercent: 100, windowMins: 10_080),
                    updatedMs: 200
                )
            ], server: server, core: "core")
            let exhaustedText = try await mountedText(host)
            let exhaustedFrames = probeFrames(in: host)
            #expect(!exhaustedText.contains("Quota"), "Expected Quota placeholder to stay cleared after 100% snapshot, got: \(exhaustedText)")
            #expect(exhaustedText.contains("100%"), "Expected 100% quota text after snapshot, got: \(exhaustedText)")
            #expect(exhaustedText.contains("Gemini 4 Neon (High)"), "Expected model label not truncated while exhausted quota compacts, got: \(exhaustedText)")
            let exhaustedQuota = try #require(accessibilityElement("composer.quota", in: host))
            #expect((exhaustedQuota.accessibilityValue?() as String?) == "Antigravity Gemini, Weekly, 100% used, 0% left, limit reached")

            let barExhausted = try #require(exhaustedFrames["composer_status_bar"])
            let modelExhausted = try #require(exhaustedFrames["composer_model"])
            let quotaExhausted = try #require(exhaustedFrames["composer_quota"])
            let loadExhausted = try #require(exhaustedFrames["composer_server_load"])
            #expect(modelExhausted.maxX < loadExhausted.minX && loadExhausted.maxX < quotaExhausted.minX)
            #expect(barExhausted.contains(quotaExhausted))
            #expect(abs(barExhausted.height - barLoading.height) < 0.5)
            #expect(abs(barExhausted.minY - barLoading.minY) < 0.5)
            #expect(modelExhausted.maxX < quotaExhausted.minX)
            #expect(abs(modelExhausted.width - modelLoading.width) < 1.0)
        }

        // Wide window (520pt): quotaControl expands back to wide variant ("36% used") with full remaining width.
        store.herdrAIQuotas[server.id] = AIQuota.rows([
            AIQuota(
                provider: "Antigravity Gemini",
                secondary: .init(usedPercent: 36, windowMins: 10_080),
                updatedMs: 300
            )
        ], server: server, core: "core")
        try await withMountedBlock(view, fixture: fixture, size: .init(width: 520, height: 220)) { host in
            let wideText = try await mountedText(host)
            #expect(wideText.contains("Gemini 4 Neon (High)"), "Expected full model label in wide bar, got: \(wideText)")
            #expect(wideText.contains("36% used"), "Expected wide quota label in wide bar, got: \(wideText)")
        }
    }

    @Test func quotaPopoverRendersAllConnectedSubscriptionsActiveBadgeAndServerLoad() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let server = fixture.store.theHerdrServer
        let rows = AIQuota.rows([
            AIQuota(
                provider: "Antigravity Gemini",
                secondary: .init(usedPercent: 34, windowMins: 10_080),
                updatedMs: 100
            ),
            AIQuota(
                provider: "Antigravity Gemini",
                template: "swarmhub-agy-111111aaaaaa",
                managedAccountId: "111111aaaaaa",
                accountLabel: "Work",
                secondary: .init(usedPercent: 78, windowMins: 10_080),
                updatedMs: 200
            ),
            AIQuota(
                provider: "Codex",
                accountId: "acct-codex",
                plan: "pro",
                secondary: .init(usedPercent: 52, windowMins: 10_080),
                updatedMs: 300
            ),
        ], server: server, core: "core")
        let active = try #require(rows.first { $0.id.template == "swarmhub-agy-111111aaaaaa" })
        let ordered = ComposerModelQuotaProjection.orderedPopoverQuotas(selected: active, all: rows)
        let snapshot = ServerLoadSnapshot(
            oneMinuteLoadAverage: 1.5,
            fiveMinuteLoadAverage: 1.2,
            fifteenMinuteLoadAverage: 0.9,
            cpuCores: 10,
            memoryTotalBytes: 17_179_869_184,
            memoryUsedBytes: 8_589_934_592,
            coreRssBytes: 67_108_864,
            activeBots: 3,
            activeHelpers: 2,
            hostname: "host-m4.local"
        )

        let details = AIQuotaDetails(
            quotas: ordered,
            activeRowID: active.id,
            serverName: server.name,
            initialServerLoad: snapshot
        )
        try await withMountedBlock(details, fixture: fixture, size: .init(width: 360, height: 480)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Current bot"), "Expected active account highlight, got: \(text)")
            #expect(text.contains("Antigravity Gemini"), "Expected full provider title without truncation, got: \(text)")
            #expect(text.contains("Work"), "Expected managed Antigravity Work label, got: \(text)")
            #expect(text.contains("Default"), "Expected default Antigravity label alongside Work, got: \(text)")
            #expect(text.contains("Codex"), "Expected Codex account in popover, got: \(text)")
            #expect(text.contains("Server Load"), "Expected Server Load section, got: \(text)")
            #expect(text.contains("host-m4.local"), "Expected hostname, got: \(text)")
            #expect(text.contains("1.50 / 1.20 / 0.90"), "Expected CPU load averages, got: \(text)")
            #expect(text.contains("Core 64 MB"), "Expected core RSS, got: \(text)")
            #expect(text.contains("3 bots") && text.contains("2 helpers"), "Expected active bots/helpers, got: \(text)")
        }

        // Graceful degradation: when server returns no load snapshot and no fallback activity, omit Server Load.
        let legacyDetails = AIQuotaDetails(
            quotas: ordered,
            activeRowID: active.id,
            serverName: server.name,
            initialServerLoad: nil,
            fallbackActivity: nil
        )
        try await withMountedBlock(legacyDetails, fixture: fixture, size: .init(width: 360, height: 420)) { host in
            let text = try await mountedText(host)
            #expect(!text.contains("Server Load"), "Expected Server Load hidden without telemetry, got: \(text)")
            #expect(text.contains("3 accounts"), "Expected 3 distinct accounts badge, got: \(text)")
        }

        // 2 Antigravity quota-group rows for a single default account must NOT show a "2 accounts" badge.
        let singleAgyRows = AIQuota.rows([
            AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 34, windowMins: 10_080), updatedMs: 100),
            AIQuota(provider: "Antigravity Claude and GPT", secondary: .init(usedPercent: 10, windowMins: 10_080), updatedMs: 100),
        ], server: server, core: "core")
        let singleAgyDetails = AIQuotaDetails(quotas: singleAgyRows, serverName: server.name)
        try await withMountedBlock(singleAgyDetails, fixture: fixture, size: .init(width: 360, height: 320)) { host in
            let text = try await mountedText(host)
            #expect(!text.contains("accounts"), "Expected single Antigravity account with 2 rows to hide accounts badge, got: \(text)")
        }

        // 4 Antigravity rows across 2 accounts (default + Work) must show "2 accounts", not "4 accounts".
        let twoAgyRows = singleAgyRows + AIQuota.rows([
            AIQuota(
                provider: "Antigravity Gemini",
                template: "swarmhub-agy-111111aaaaaa",
                managedAccountId: "111111aaaaaa",
                accountLabel: "Work",
                secondary: .init(usedPercent: 78, windowMins: 10_080),
                updatedMs: 200
            ),
            AIQuota(
                provider: "Antigravity Claude and GPT",
                template: "swarmhub-agy-111111aaaaaa",
                managedAccountId: "111111aaaaaa",
                accountLabel: "Work",
                secondary: .init(usedPercent: 15, windowMins: 10_080),
                updatedMs: 200
            ),
        ], server: server, core: "core")
        let twoAgyDetails = AIQuotaDetails(quotas: twoAgyRows, serverName: server.name)
        try await withMountedBlock(twoAgyDetails, fixture: fixture, size: .init(width: 360, height: 420)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("2 accounts"), "Expected 2 distinct accounts badge for 4 Antigravity rows across 2 accounts, got: \(text)")
            #expect(!text.contains("4 accounts"), "Must not double-count Antigravity quota groups, got: \(text)")
        }
    }

    // MARK: Who works, beside the server load (#todo-6821)

    private func setTurn(_ state: String, backgroundOnly: Bool? = nil, of bot: Bot, in store: AppStore) {
        let agent = HerdrClient.Agent(address: "agent-\(bot.name)", name: bot.herdrAgentName, state: "live", createdMs: 1, template: nil,
                                      status: .init(state: state), backgroundOnly: backgroundOnly)
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: store.herdrServer(for: bot), agent: agent)
    }

    private func helper(_ id: String, _ status: String = "working", state: String = "live", openTask: Bool? = nil,
                        answered: Bool? = false) -> HerdrClient.Helper {
        .init(address: id, createdMs: 2, name: id, openTask: openTask, state: state, status: .init(state: status), answered: answered)
    }

    private func setHelpers(_ helpers: [HerdrClient.Helper], threads: [HerdrClient.NativeThread]? = nil, of bot: Bot, in store: AppStore) {
        let parent = HerdrClient.AgentRef(address: "agent-\(bot.name)", createdMs: 1)
        store.herdrHelpers[HerdrHelperParent(botID: bot.id)] = .init(core: "c", parent: parent, helpers: helpers, claudeThreads: threads)
    }

    @Test func workingAgentsAreBotsAtATurnAndHelpersAtATask() throws {
        let (store, server) = makeStore()
        #expect(store.workingAgents(on: server) == nil, "a server that was not read is not one where nobody works")

        let atTurn = Bot(name: "Turn", backend: .herdr), alsoAtTurn = Bot(name: "Running", backend: .herdr)
        let script = Bot(name: "Script", backend: .herdr), idle = Bot(name: "Idle", backend: .herdr)
        let waiting = Bot(name: "Waiting", backend: .herdr), elsewhere = Bot(name: "Elsewhere", backend: .herdr)
        store.bots = [atTurn, alsoAtTurn, script, idle, waiting, elsewhere]
        let other = HerdrServer(id: "other", name: "Studio", kind: .address, address: "http://studio.test")
        store.saveHerdrServers([server, other])
        store.setHerdrServer(other.id, for: elsewhere)

        store.helperRosters[server.id] = .available(unattributed: 0)
        #expect(store.workingAgents(on: server) == WorkingAgentCounts(bots: 0, helpers: 0))

        setTurn("working", of: atTurn, in: store)
        setTurn("running", of: alsoAtTurn, in: store)
        setTurn("working", backgroundOnly: true, of: script, in: store)
        setTurn("idle", of: idle, in: store)
        setTurn("blocked", of: waiting, in: store)
        setTurn("working", of: elsewhere, in: store)
        #expect(store.workingAgents(on: server) == WorkingAgentCounts(bots: 2, helpers: 0))

        // The helpers of an idle bot count, the bot does not. Answered, failed, waiting and closed ones do not count.
        setHelpers([
            helper("a"), helper("b", openTask: true),
            helper("answered", "working", answered: true), helper("failed", "error"), helper("blocked", "blocked"),
            helper("done", "done"), helper("released", "idle", openTask: false),
            helper("stopped", "working", state: "finished"), helper("gone", "working", state: "gone"),
        ], threads: ["working", "answered", "stopped", "error"].map {
            HerdrClient.NativeThread(id: "thread-\($0)", parent: "root", runtime: .claude, name: "Review", model: nil, createdMs: 2, state: $0, task: "", reply: "")
        }, of: idle, in: store)
        setHelpers([helper("c")], of: atTurn, in: store)
        setHelpers([helper("d")], of: elsewhere, in: store)
        let counts = try #require(store.workingAgents(on: server))
        #expect(counts == WorkingAgentCounts(bots: 2, helpers: 4), "a, b, c and the working thread")
        #expect(counts.total == counts.bots + counts.helpers)
        #expect(store.workingAgents(on: other) == WorkingAgentCounts(bots: 1, helpers: 1))

        // Details lists the same helpers.
        let listed = [atTurn, alsoAtTurn, script, idle, waiting].map {
            HerdrActiveHelpersSection.scopedOverview(store.herdrHelperOverview, for: $0, on: server)
        }
        #expect(listed.reduce(0) { $0 + $1.rows.count + $1.nativeRows.count } == counts.helpers)

        // The same helper under a second parent is still one helper.
        store.herdrHelpers[HerdrHelperParent(botID: atTurn.id, groupRuntime: "group-x")] =
            .init(core: "c", parent: .init(address: "group", createdMs: 1), helpers: [helper("c")])
        #expect(store.workingAgents(on: server) == counts)
    }

    @Test func aWorkspaceReadCountsATurnInAGroupButNoLeftOverScript() async throws {
        let bot = Bot(name: "Composer", backend: .herdr)
        let directName = bot.herdrAgentName
        let groupName = LockedValue(""), groupState = LockedValue("working")
        let fixture = ServerFixture { request in
            guard request.url?.path == "/api/workspace" else { return (404, [:]) }
            let agents: [[String: Any]] = [
                ["address": "t1", "created_ms": 1, "name": directName, "state": "live", "ready": true,
                 "status": ["state": "working"], "background_only": true],
                ["address": "t2", "created_ms": 2, "name": groupName.current, "state": "live", "ready": true,
                 "status": ["state": groupState.current]],
            ]
            return (200, ["core": "c", "templates": [], "agents": agents, "helper_session_parents": [], "archived_helper_parents": []])
        }
        let store = fixture.store
        store.launchWorkEnabled = false
        let group = GroupChat(name: "Group", memberIDs: [bot.id])
        store.bots = [bot]
        store.groups = [group]
        let session = try #require(HerdrBackend.groupRuntimeName(sessionID: store.turnSessionID(in: group, bot: bot), botID: bot.id))
        _ = groupName.swap(session)

        await store.refreshHerdrHelpers(on: fixture.server.id)
        #expect(store.workingAgents(on: fixture.server) == WorkingAgentCounts(bots: 1, helpers: 0))
        _ = groupState.swap("done")
        await store.refreshHerdrHelpers(on: fixture.server.id)
        #expect(store.workingAgents(on: fixture.server) == WorkingAgentCounts(bots: 0, helpers: 0))
    }

    @Test func workingAgentTextsFitTheirPlaceAndLanguage() {
        let counts = WorkingAgentCounts(bots: 2, helpers: 4)
        #expect(counts.wideText(locale: "en") == "6 (2b · 4h)")
        #expect(counts.wideText(locale: "pl") == "6 (2b · 4p)")
        #expect(counts.narrowText == "6")
        #expect(counts.breakdown(locale: "en") == "Bots: 2 · Helpers: 4 · Total: 6")
        #expect(counts.breakdown(locale: "de") == "Bots: 2 · Helfer: 4 · Gesamt: 6")

        let nobody = WorkingAgentCounts(bots: 0, helpers: 0)
        #expect(nobody.wideText(locale: "en") == "0" && nobody.narrowText == "0")
        #expect(nobody.breakdown(locale: "en") == "Bots: 0 · Helpers: 0 · Total: 0")

        // The tooltip and VoiceOver.
        #expect(counts.summary(locale: "en") == "Working now: 2 bots, 4 helpers, 6 total")
        #expect(counts.summary(locale: "pl") == "Teraz pracują – boty: 2, pomocnicy: 4, razem: 6")
        #expect(nobody.summary(locale: "en") == "Working now: 0 bots, 0 helpers, 0 total")
        #expect(WorkingAgentCounts(bots: 1, helpers: 3).summary(locale: "en") == "Working now: 1 bot, 3 helpers, 4 total")
        #expect(WorkingAgentCounts(bots: 2, helpers: 1).summary(locale: "en") == "Working now: 2 bots, 1 helper, 3 total")
        #expect(WorkingAgentCounts(bots: 1, helpers: 1).summary(locale: "en") == "Working now: 1 bot, 1 helper, 2 total")

        for locale in L10n.supportedLocales where locale != "en" {
            #expect(counts.summary(locale: locale) != counts.summary(locale: "en"), "\(locale)")
            #expect(counts.wideText(locale: locale).hasPrefix("6 ("), "\(locale)")
        }
    }

    @Test func workingAgentsStandBesideTheLoadAndFollowTheStore() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        let server = store.theHerdrServer
        let template = makeTemplate(name: "swarmhub-antigravity", harness: "Antigravity CLI", displayName: "Gemini", modelAgent: "Antigravity",
                                    models: [.init(id: "gemini-4-neon-high", label: "Gemini 4 Neon (High)")])
        let bot = Bot(name: "Composer", backend: .herdr), other = Bot(name: "Second", backend: .herdr)
        store.bots = [bot, other]
        store.setHerdrTemplate(template.name, for: bot)
        store.setHerdrModel("gemini-4-neon-high", for: bot)
        var reading = HerdrAgentReading(templates: [template], ownTemplate: template.name, sharedTemplate: nil,
                                        ownModel: "gemini-4-neon-high", offered: template.models ?? [])
        reading.catalogServer = server
        store.herdrAgentReadings[bot.id] = reading
        store.herdrAIQuotas[server.id] = AIQuota.rows([
            AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 36, windowMins: 10_080), updatedMs: 100),
        ], server: server, core: "core")
        store.herdrPolling.serverLoad(for: server).record(.init(oneMinuteLoadAverage: 2.5))
        store.helperRosters[server.id] = .available(unattributed: 0)

        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let originalEnhanced = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(originalEnhanced ?? false, forAttribute: enhanced) }

        let view = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: false, send: {}, stop: {},
            statusBar: AnyView(ComposerModelQuotaBar(store: store, bot: bot))
        ).environment(\.locale, Locale(identifier: "en_US"))
        for width in [320.0, 520.0] {
            setTurn("idle", of: bot, in: store)
            setTurn("working", backgroundOnly: true, of: other, in: store)
            setHelpers([], of: bot, in: store)
            try await withMountedBlock(view, fixture: fixture, size: .init(width: width, height: 220)) { host in
                @MainActor func shownWidth(_ counts: WorkingAgentCounts) async throws -> CGFloat {
                    _ = try await mountedText(host) // Lets the layout settle.
                    let element = try #require(accessibilityElement("composer.workingAgents", in: host), "No count at \(width)")
                    #expect((element.accessibilityValue?() as String?) == counts.summary())
                    let frames = probeFrames(in: host)
                    let bar = try #require(frames["composer_status_bar"])
                    let model = try #require(frames["composer_model"])
                    let load = try #require(frames["composer_server_load"])
                    let working = try #require(frames["composer_working_agents"])
                    let quota = try #require(frames["composer_quota"])
                    #expect(model.maxX < load.minX && load.maxX < working.minX && working.maxX < quota.minX)
                    #expect(bar.contains(working) && bar.contains(quota))
                    #expect(abs(bar.height - ComposerMetrics.statusBarHeight) < 1.0)
                    return working.width
                }

                let nobody = try await shownWidth(.init(bots: 0, helpers: 0))
                setTurn("working", of: bot, in: store)
                setTurn("working", of: other, in: store)
                setHelpers(["a", "b", "c", "d"].map { helper($0) }, of: bot, in: store)
                let busy = try await shownWidth(.init(bots: 2, helpers: 4))
                // One digit takes the place of another; the bots and helpers need much more room than that.
                #expect(width < 400 ? abs(busy - nobody) < 4 : busy > nobody + 20, "\(nobody) then \(busy) at \(width)")

                setTurn("working", backgroundOnly: true, of: other, in: store)
                setHelpers([helper("a", answered: true), helper("b")], of: bot, in: store)
                _ = try await shownWidth(.init(bots: 1, helpers: 1))
            }
        }
    }

    @Test func quotaPopoverSaysWhoWorksInPlaceOfTheServersCount() async throws {
        let counts = WorkingAgentCounts(bots: 2, helpers: 4)
        let snapshot = ServerLoadSnapshot(oneMinuteLoadAverage: 1.5, activeBots: 3, activeHelpers: 2)
        let display = ServerLoadDisplay.project(snapshot: snapshot, fallbackServerName: "Studio", working: counts)
        #expect(display.workingLine == counts.breakdown() && display.activityLine == nil)
        let withoutApp = ServerLoadDisplay.project(snapshot: snapshot, fallbackServerName: "Studio")
        #expect(withoutApp.workingLine == nil && withoutApp.activityLine == "3 bots · 2 helpers")

        let fixture = ServerFixture { _ in (404, [:]) }
        let server = fixture.store.theHerdrServer
        let rows = AIQuota.rows([
            AIQuota(provider: "Codex", secondary: .init(usedPercent: 52, windowMins: 10_080), updatedMs: 300),
        ], server: server, core: "core")
        let app = NSApplication.shared
        let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
        let originalEnhanced = app.accessibilityAttributeValue(enhanced)
        app.accessibilitySetValue(true, forAttribute: enhanced)
        defer { app.accessibilitySetValue(originalEnhanced ?? false, forAttribute: enhanced) }
        let details = AIQuotaDetails(quotas: rows, serverName: server.name, initialServerLoad: snapshot, workingAgents: { counts })
        try await withMountedBlock(details, fixture: fixture, size: .init(width: 360, height: 360)) { host in
            _ = try await mountedText(host) // Lets the layout settle.
            let row = try #require(accessibilityElement("quota.popover.workingAgents", in: host))
            #expect((row.accessibilityValue?() as String?) == counts.breakdown())
        }
    }
}
