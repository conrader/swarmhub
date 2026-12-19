import Foundation
import Testing
@testable import AgentApp

@Test func serverLoadUsesTheAuthenticatedBridgeAndAllowsMissingReadings() async throws {
    let bridge = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/server-load", request.httpMethod == "GET" else { return (404, [:]) }
        switch request.value(forHTTPHeaderField: "Authorization") {
        case "Bearer current": return (200, ["one_minute_load_average": 0.0])
        case "Bearer unavailable": return (200, ["one_minute_load_average": NSNull()])
        default: return (404, [:])
        }
    }
    let baseURL = try #require(URL(string: "http://\(bridge.host)"))
    let current = HerdrClient(baseURL: baseURL, token: "current", session: bridge.session)
    let unavailable = HerdrClient(baseURL: baseURL, token: "unavailable", session: bridge.session)
    let older = HerdrClient(baseURL: baseURL, token: "older", session: bridge.session)
    #expect(try await current.serverLoadAverage() == 0)
    #expect(try await unavailable.serverLoadAverage() == nil)
    #expect((try? await older.serverLoadAverage()) == nil)
}

@Test func aiQuotaDecodesTheWorkspaceFeedAndFindsTheWeeklyWindow() throws {
    let feed = Data("""
    [{"provider":"Codex","plan":"prolite","primary":{"used_percent":12,"window_mins":300,"resets_at":1796060000},
      "secondary":{"used_percent":58,"window_mins":10080,"resets_at":1796400000},"updated_ms":1796056000000}]
    """.utf8)
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    let quota = try #require(try decoder.decode([AIQuota].self, from: feed).first)
    #expect(quota.weekly?.usedPercent == 58 && quota.shortWindow?.usedPercent == 12)
    #expect(quota.planLabel == "Pro Lite")
    #expect(AIQuota.name(of: quota.weekly!) == "Weekly" && AIQuota.name(of: quota.shortWindow!) == "5-hour")
    #expect(quota.weekly?.resetDate == Date(timeIntervalSince1970: 1_796_400_000))

    // Without lengths the longer window is taken as weekly; two short windows have none.
    let unnamed = AIQuota(provider: "Codex", primary: .init(usedPercent: 3), secondary: .init(usedPercent: 40), updatedMs: 1)
    #expect(unnamed.weekly?.usedPercent == 40 && unnamed.shortWindow?.usedPercent == 3)
    let short = AIQuota(provider: "Codex", primary: .init(usedPercent: 9, windowMins: 300), updatedMs: 1)
    #expect(short.weekly == nil && short.shortWindow?.usedPercent == 9)
    #expect(AIQuota.name(of: .init(usedPercent: 0, windowMins: 43_200)) == "30-day")
}

@Test func aiQuotaKeepsAlternatingAccountsAndWorkspacesSeparate() throws {
    let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
    let other = HerdrServer(id: "two", name: "Laptop", kind: .local, address: "")
    let feed = Data("""
    [{"provider":"Codex","account_id":"A","plan":"pro","primary":{"used_percent":10,"resets_at":111},"updated_ms":1},
     {"provider":"Codex","account_id":"B","plan":"plus","secondary":{"used_percent":81,"resets_at":222},"updated_ms":2},
     {"provider":"Codex","account_id":"A","plan":"pro","primary":{"used_percent":13,"resets_at":111},"updated_ms":3},
     {"provider":"Codex","account_id":"B","secondary":{"used_percent":82},"updated_ms":4}]
    """.utf8)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let readings = try decoder.decode([AIQuota].self, from: feed)
    let rows = AIQuota.rows(readings, server: server, core: "core")
    #expect(rows.map(\.id.account) == ["A", "B"])
    let a = rows[0], b = rows[1]
    #expect(a.quota.planLabel == "Pro" && a.quota.primary == .init(usedPercent: 13, resetsAt: 111))
    #expect(a.quota.secondary == nil && a.sourceLabel == "Studio · A")
    #expect(b.quota.plan == nil && b.quota.primary == nil && b.sourceLabel == "Studio · B")
    #expect(b.quota.weekly == .init(usedPercent: 82))
    let previous = AIQuota.rows(Array(readings.prefix(2)), server: server, core: "core")
    #expect(previous.map(\.id) == rows.map(\.id))
    #expect(previous[1].quota.planLabel == "Plus" && previous[1].quota.weekly?.resetsAt == 222)
    #expect(AIQuota.rows(readings, server: other, core: "core")[0].id != a.id)
    #expect(AIQuota.rows(readings, server: server, core: "replacement")[0].id != a.id)
    let legacy = AIQuota(provider: "Codex", updatedMs: 1)
    #expect(AIQuota.rows([legacy], server: server, core: nil)[0].id != AIQuota.rows([legacy], server: other, core: nil)[0].id)
    #expect(AIQuota.level(79) == .normal && AIQuota.level(80) == .high && AIQuota.level(95) == .critical)
}

@Test func aiQuotaListsClaudeAndAntigravityGroupsBesideCodex() throws {
    let server = HerdrServer(id: "one", name: "dmt", kind: .local, address: "")
    let feed = Data("""
    [{"provider":"Codex","account_id":"A","primary":{"used_percent":33,"window_mins":300},"updated_ms":1},
     {"provider":"Claude","account_id":"7699d417","plan":"Ultra","primary":{"used_percent":24,"window_mins":300,"resets_at":1738425600},
      "secondary":{"used_percent":48,"window_mins":10080,"resets_at":1796590800},"updated_ms":2},
     {"provider":"Antigravity Gemini","primary":{"used_percent":0,"window_mins":300,"resets_at":1796377409},
      "secondary":{"used_percent":99,"window_mins":10080,"resets_at":1796714527},"updated_ms":3},
     {"provider":"Antigravity Claude and GPT","primary":{"used_percent":0,"window_mins":300},
      "secondary":{"used_percent":0,"window_mins":10080},"updated_ms":3}]
    """.utf8)
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    let rows = AIQuota.rows(try decoder.decode([AIQuota].self, from: feed), server: server, core: "core")
    #expect(rows.map(\.id.provider) == ["Antigravity Claude and GPT", "Antigravity Gemini", "Claude", "Codex"])
    let claude = try #require(rows.first { $0.id.provider == "Claude" })
    #expect(claude.sourceLabel == "dmt · 7699d417" && claude.quota.planLabel == "Ultra")
    #expect(claude.quota.weekly?.usedPercent == 48 && AIQuota.name(of: claude.quota.shortWindow!) == "5-hour")
    let gemini = try #require(rows.first { $0.id.provider == "Antigravity Gemini" })
    #expect(gemini.sourceLabel == "dmt" && gemini.quota.weekly?.usedPercent == 99 && AIQuota.level(99) == .critical)
    #expect(gemini.quota.weekly?.resetDate == Date(timeIntervalSince1970: 1_796_714_527))
    #expect(!AIQuota.footnote.contains("not shown yet") && AIQuota.footnote.contains("up-to-date servers"))
}

@Test func aiQuotaMatchesSelectedBotProviderAndModelGroup() throws {
    let ovh = HerdrServer(id: "ovh", name: "ovh", kind: .ssh, address: "ovh")
    let dmt = HerdrServer(id: "dmt", name: "dmt", kind: .ssh, address: "dmt")
    let rows = AIQuota.rows([
        AIQuota(provider: "Codex", accountId: "A", secondary: .init(usedPercent: 93, windowMins: 10080), updatedMs: 10),
        AIQuota(provider: "Claude", accountId: "C", secondary: .init(usedPercent: 48, windowMins: 10080), updatedMs: 10),
        AIQuota(provider: "Antigravity Gemini", primary: .init(usedPercent: 22, windowMins: 300), secondary: .init(usedPercent: 36, windowMins: 10080), updatedMs: 10),
        AIQuota(provider: "Antigravity Claude and GPT", primary: .init(usedPercent: 1, windowMins: 300), secondary: .init(usedPercent: 4, windowMins: 10080), updatedMs: 10),
    ], server: ovh, core: "core") + AIQuota.rows([
        AIQuota(provider: "Codex", accountId: "B", secondary: .init(usedPercent: 12, windowMins: 10080), updatedMs: 10),
    ], server: dmt, core: "core")

    // Antigravity Neon -> Antigravity Gemini (36%)
    let neon = try #require(AIQuota.matching(
        in: rows, serverID: "ovh", program: "Antigravity", template: "swarmhub-antigravity",
        modelID: "gemini-4-neon-high", modelLabel: "Gemini 4 Neon (High)"
    ))
    #expect(neon.id.provider == "Antigravity Gemini" && neon.quota.weekly?.usedPercent == 36)

    // Antigravity Sonnet -> Antigravity Claude and GPT (4%)
    let agClaude = try #require(AIQuota.matching(
        in: rows, serverID: "ovh", program: "Antigravity", template: "swarmhub-antigravity",
        modelID: "claude-sonnet-5-5-medium", modelLabel: nil
    ))
    #expect(agClaude.id.provider == "Antigravity Claude and GPT" && agClaude.quota.weekly?.usedPercent == 4)

    // Codex scoped per server (ovh 93% vs dmt 12%)
    let ovhCodex = try #require(AIQuota.matching(
        in: rows, serverID: "ovh", program: "Codex", template: "swarmhub-codex", modelID: "gpt-6.2-sol", modelLabel: nil
    ))
    let dmtCodex = try #require(AIQuota.matching(
        in: rows, serverID: "dmt", program: "Codex", template: "swarmhub-codex", modelID: "gpt-6.2-sol", modelLabel: nil
    ))
    #expect(ovhCodex.quota.weekly?.usedPercent == 93 && dmtCodex.quota.weekly?.usedPercent == 12)

    // Claude Code -> Claude (48%), distinct from Antigravity Claude
    let claude = try #require(AIQuota.matching(
        in: rows, serverID: "ovh", program: "Claude", template: "swarmhub-claude", modelID: "claude-opus-5-5", modelLabel: nil
    ))
    #expect(claude.id.provider == "Claude" && claude.quota.weekly?.usedPercent == 48)

    // Antigravity CLI with server display_name "Gemini" and custom/default template still matches Antigravity Gemini
    let displayGemini = try #require(AIQuota.matching(
        in: rows, serverID: "ovh", program: "Gemini", harness: "Antigravity CLI", template: nil,
        modelID: "gemini-4-neon-high", modelLabel: nil
    ))
    #expect(displayGemini.id.provider == "Antigravity Gemini" && displayGemini.quota.weekly?.usedPercent == 36)

    // Substrings like "pro1" / "pro3" must not trigger word-boundary "o1"/"o3" Claude/GPT match
    let pro1 = try #require(AIQuota.matching(
        in: rows, serverID: "ovh", program: "Gemini", template: "swarmhub-antigravity",
        modelID: "gemini-pro1-preview", modelLabel: nil
    ))
    #expect(pro1.id.provider == "Antigravity Gemini")

    // Single Antigravity Gemini row must not cross-match an Antigravity Claude/GPT bot
    let geminiOnly = AIQuota.rows([
        AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 36, windowMins: 10080), updatedMs: 10),
    ], server: ovh, core: "core")
    #expect(AIQuota.matching(
        in: geminiOnly, serverID: "ovh", program: "Gemini", template: "swarmhub-antigravity",
        modelID: "claude-sonnet-5-5-medium", modelLabel: nil
    ) == nil)

    // Multi-account tie-breaker prefers fresher reading over stale exhausted account
    let multiCodex = AIQuota.rows([
        AIQuota(provider: "Codex", accountId: "old", secondary: .init(usedPercent: 100, windowMins: 10080), updatedMs: 10),
        AIQuota(provider: "Codex", accountId: "fresh", secondary: .init(usedPercent: 12, windowMins: 10080), updatedMs: 20),
    ], server: ovh, core: "core")
    let freshCodex = try #require(AIQuota.matching(
        in: multiCodex, serverID: "ovh", program: "Codex", template: "swarmhub-codex", modelID: "gpt-6.2-sol", modelLabel: nil
    ))
    #expect(freshCodex.id.account == "fresh" && freshCodex.quota.weekly?.usedPercent == 12)

    // OpenCode reports no limits even with a custom template name containing "claude"
    #expect(AIQuota.matching(
        in: rows, serverID: "ovh", program: "OpenCode", template: "opencode-claude", modelID: "claude-sonnet-5-5", modelLabel: nil
    ) == nil)
}

@MainActor
@Test func aiQuotaSelectedBotFollowsSelectionAndAttentionState() throws {
    let defaults = isolatedDefaults()
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let server = store.theHerdrServer
    let bot = Bot(name: "SwarmHub")
    bot.backend = .herdr
    store.bots = [bot]
    store.setHerdrTemplate("swarmhub-antigravity", for: bot)
    store.setHerdrModel("gemini-4-neon-high", for: bot)
    let rows = AIQuota.rows([
        AIQuota(provider: "Codex", secondary: .init(usedPercent: 93, windowMins: 10080), updatedMs: 10),
        AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 36, windowMins: 10080), updatedMs: 10),
    ], server: server, core: "core")

    // Selected Neon bot resolves to "Neon" + Antigravity Gemini (36%)
    store.selectedBot = bot
    store.selectedGroup = nil
    store.showOnlyAttention = false
    let selected = try #require(store.selectedBotQuota(in: rows))
    #expect(selected.label == "Neon" && selected.row.id.provider == "Antigravity Gemini" && selected.row.quota.weekly?.usedPercent == 36)

    // Non-herdr bots return nil
    let mockBot = Bot(name: "Mock")
    mockBot.backend = .mock
    store.selectedBot = mockBot
    #expect(store.selectedBotQuota(in: rows) == nil)
    store.selectedBot = bot

    // Needs Attention hides bot-specific match so footer falls back to all-quotas summary
    store.showOnlyAttention = true
    #expect(store.selectedBotQuota(in: rows) == nil)
    store.showOnlyAttention = false

    // Group selection hides bot-specific match
    store.selectedGroup = GroupChat(name: "Ops", memberIDs: [bot.id])
    #expect(store.selectedBotQuota(in: rows) == nil)
}

@Test(arguments: ["codex", "claude", "antigravity", "gemini", "opencode"])
func managedQuotaNeverUsesAnotherAccount(program: String) throws {
    let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
    let provider = program == "antigravity" ? "Antigravity Gemini" : program.capitalized
    let prefix = program == "antigravity" ? "swarmhub-agy" : "swarmhub-\(program)"
    let template = "\(prefix)-123456abcdef"
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let feed = Data("""
    [{"provider":"\(provider)","updated_ms":5},
     {"provider":"\(provider)","updated_ms":1,"template":"\(template)","managed_account_id":"123456abcdef"}]
    """.utf8)
    let rows = AIQuota.rows(try decoder.decode([AIQuota].self, from: feed), server: server, core: "core")
    #expect(rows.count == 2)
    func match(_ name: String) -> AIQuota.Row? {
        AIQuota.matching(in: rows, serverID: server.id, program: program, template: name, modelID: nil, modelLabel: nil)
    }
    #expect(match("\(prefix)-0123456789ab") == nil)
    if program == "opencode" || program == "gemini" {
        #expect(match(template) == nil)
    } else {
        #expect(match(template)?.quota.managedAccountId == "123456abcdef")
        #expect(match("swarmhub-\(program)")?.quota.updatedMs == 5)
    }
}

@Test func agyQuotaRequiresTheExactManagedTemplateEvenWithoutProgramMetadata() {
    let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
    let template = "swarmhub-agy-123456abcdef"
    let fallback = AIQuota(provider: "Antigravity Gemini", updatedMs: 99)
    let managed = AIQuota(provider: fallback.provider, template: template, managedAccountId: "123456abcdef", updatedMs: 1)
    func match(_ name: String, _ readings: [AIQuota]) -> AIQuota.Row? {
        AIQuota.matching(in: AIQuota.rows(readings, server: server, core: nil), serverID: server.id,
                         program: nil, template: name, modelID: "gemini-4-neon", modelLabel: nil)
    }
    #expect(match(template, [fallback, managed])?.quota == managed)
    #expect(match(template, [fallback]) == nil)
    #expect(match("swarmhub-agy-incorrect", [fallback]) == nil)
    var inconsistent = managed
    inconsistent.managedAccountId = "0123456789ab"
    #expect(match(template, [inconsistent]) == nil)
}

@Test(arguments: ["codex", "claude", "agy", "antigravity", "gemini", "opencode"])
func malformedManagedQuotaNeverMatchesDefault(prefix: String) {
    let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
    let readings = ["Codex", "Claude", "Antigravity Gemini"].map { AIQuota(provider: $0, updatedMs: 1) }
    let rows = AIQuota.rows(readings, server: server, core: nil)
    for id in ["", "123456abcde", "123456abcdef0", "123456abcdeG", "123456ABCDEF", "extra-123456abcdef"] {
        let template = "swarmhub-\(prefix)-\(id)"
        #expect(AIQuota.matching(in: rows, serverID: server.id, program: prefix, template: template,
                                 modelID: nil, modelLabel: nil) == nil)
    }
}

@Test func aiQuotaDecodesAccountLabelAndResetCountdownForMultipleSubscriptions() throws {
    let server = HerdrServer(id: "s1", name: "Studio", kind: .local, address: "")
    let feed = Data("""
    [{"provider":"Antigravity Gemini","secondary":{"used_percent":30,"window_mins":10080,"resets_at":1800100000},"updated_ms":100},
     {"provider":"Antigravity Gemini","template":"swarmhub-agy-111111aaaaaa","managed_account_id":"111111aaaaaa","account_label":"Work","secondary":{"used_percent":72,"window_mins":10080,"resets_at":1800200000},"updated_ms":200},
     {"provider":"Codex","template":"swarmhub-codex-222222bbbbbb","managed_account_id":"222222bbbbbb","account_label":"Team","plan":"pro","primary":{"used_percent":14,"window_mins":300},"secondary":{"used_percent":55,"window_mins":10080},"updated_ms":300},
     {"provider":"Claude","account_id":"acct-c","plan":"Max","secondary":{"used_percent":40,"window_mins":10080},"updated_ms":400}]
    """.utf8)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let rows = AIQuota.rows(try decoder.decode([AIQuota].self, from: feed), server: server, core: "core")
    #expect(rows.count == 4)

    let defaultAgy = try #require(rows.first { $0.id.provider == "Antigravity Gemini" && $0.id.template == nil })
    let workAgy = try #require(rows.first { $0.id.template == "swarmhub-agy-111111aaaaaa" })
    let teamCodex = try #require(rows.first { $0.id.template == "swarmhub-codex-222222bbbbbb" })

    #expect(workAgy.sourceLabel == "Studio · Work")
    #expect(teamCodex.sourceLabel == "Studio · Team")
    #expect(defaultAgy.displaySourceLabel(hasMultipleAccountsForProvider: true) == "Studio · Default")
    #expect(defaultAgy.displaySourceLabel(hasMultipleAccountsForProvider: false) == "Studio")

    let now = Date(timeIntervalSince1970: 1_800_000_000)
    #expect(AIQuota.resetCountdown(to: now.addingTimeInterval(2 * 86_400 + 5 * 3_600), now: now) == "in 2d 5h")
    #expect(AIQuota.resetCountdown(to: now.addingTimeInterval(3 * 3_600 + 15 * 60), now: now) == "in 3h 15m")
    #expect(AIQuota.resetCountdown(to: now.addingTimeInterval(42 * 60), now: now) == "in 42m")
    #expect(AIQuota.resetCountdown(to: now.addingTimeInterval(30), now: now) == "in <1m")
    #expect(AIQuota.resetCountdown(to: now.addingTimeInterval(-10), now: now) == nil)
}

@Test func serverLoadSnapshotDecodesFullAndLegacyPayloadsAndDegradesGracefully() async throws {
    let bridge = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/server-load", request.httpMethod == "GET" else { return (404, [:]) }
        switch request.value(forHTTPHeaderField: "Authorization") {
        case "Bearer full":
            return (200, [
                "one_minute_load_average": 2.5,
                "five_minute_load_average": 1.8,
                "fifteen_minute_load_average": 1.2,
                "cpu_cores": 10,
                "memory_total_bytes": 25_769_803_776,
                "memory_used_bytes": 12_884_901_888,
                "core_rss_bytes": 50_331_648,
                "active_bots": 2,
                "active_helpers": 1,
                "hostname": "mini-test.local",
            ])
        case "Bearer legacy":
            return (200, ["one_minute_load_average": 0.75])
        default:
            return (404, [:])
        }
    }
    let baseURL = try #require(URL(string: "http://\(bridge.host)"))
    let fullClient = HerdrClient(baseURL: baseURL, token: "full", session: bridge.session)
    let legacyClient = HerdrClient(baseURL: baseURL, token: "legacy", session: bridge.session)

    let full = try await fullClient.serverLoad()
    #expect(full.hostname == "mini-test.local")
    #expect(full.cpuCores == 10)
    #expect(full.cpuLoadPercent == 25)
    #expect(full.memoryUsedPercent == 50)
    #expect(full.activeBots == 2 && full.activeHelpers == 1)

    let fullDisplay = ServerLoadDisplay.project(snapshot: full, fallbackServerName: "Studio")
    #expect(fullDisplay.isVisible)
    #expect(fullDisplay.hostLabel == "mini-test.local")
    #expect(fullDisplay.cpuLine == "2.50 / 1.80 / 1.20 · 25% (10c)")
    #expect(fullDisplay.memoryLine == "12.0 GB / 24.0 GB (50%) · Core 48 MB")
    #expect(fullDisplay.activityLine == "2 bots · 1 helper")

    // Older server that only sends one_minute_load_average degrades cleanly and uses fallback activity.
    let legacy = try await legacyClient.serverLoad()
    let legacyDisplay = ServerLoadDisplay.project(
        snapshot: legacy,
        fallbackServerName: "OlderHost",
        fallbackActiveBots: 1,
        fallbackActiveHelpers: 0
    )
    #expect(legacyDisplay.isVisible)
    #expect(legacyDisplay.hostLabel == "OlderHost")
    #expect(legacyDisplay.cpuLine == "1m 0.75")
    #expect(legacyDisplay.memoryLine == nil)
    #expect(legacyDisplay.activityLine == "1 bot · 0 helpers")

    // Absent telemetry and absent fallback omits the Server Load section cleanly.
    let emptyDisplay = ServerLoadDisplay.project(snapshot: nil, fallbackServerName: "OlderHost")
    #expect(!emptyDisplay.isVisible)
}

@Test func aiQuotaDistinctAccountCountDeduplicatesAntigravityQuotaGroups() {
    let studio = HerdrServer(id: "s1", name: "Studio", kind: .local, address: "")
    let remote = HerdrServer(id: "s2", name: "Remote", kind: .ssh, address: "remote")

    // 2 Antigravity rows (Gemini + Claude and GPT) for 1 default account -> 1 distinct account.
    let singleAccountRows = AIQuota.rows([
        AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 30, windowMins: 10_080), updatedMs: 10),
        AIQuota(provider: "Antigravity Claude and GPT", secondary: .init(usedPercent: 5, windowMins: 10_080), updatedMs: 10),
    ], server: studio, core: "core")
    #expect(singleAccountRows.count == 2)
    #expect(AIQuota.distinctAccountCount(in: singleAccountRows) == 1)

    // 4 Antigravity rows across 2 accounts (default + managed Work) -> 2 distinct accounts.
    let twoAccountRows = AIQuota.rows([
        AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 30, windowMins: 10_080), updatedMs: 10),
        AIQuota(provider: "Antigravity Claude and GPT", secondary: .init(usedPercent: 5, windowMins: 10_080), updatedMs: 10),
        AIQuota(
            provider: "Antigravity Gemini",
            template: "swarmhub-agy-111111aaaaaa",
            managedAccountId: "111111aaaaaa",
            accountLabel: "Work",
            secondary: .init(usedPercent: 70, windowMins: 10_080),
            updatedMs: 20
        ),
        AIQuota(
            provider: "Antigravity Claude and GPT",
            template: "swarmhub-agy-111111aaaaaa",
            managedAccountId: "111111aaaaaa",
            accountLabel: "Work",
            secondary: .init(usedPercent: 12, windowMins: 10_080),
            updatedMs: 20
        ),
    ], server: studio, core: "core")
    #expect(twoAccountRows.count == 4)
    #expect(AIQuota.distinctAccountCount(in: twoAccountRows) == 2)

    // Adding 2 Codex accounts on Studio + 1 Antigravity account on Remote (2 rows) -> 5 distinct accounts.
    let mixedRows = twoAccountRows + AIQuota.rows([
        AIQuota(provider: "Codex", accountId: "acct-a", secondary: .init(usedPercent: 20, windowMins: 10_080), updatedMs: 30),
        AIQuota(provider: "Codex", accountId: "acct-b", secondary: .init(usedPercent: 40, windowMins: 10_080), updatedMs: 30),
    ], server: studio, core: "core") + AIQuota.rows([
        AIQuota(provider: "Antigravity Gemini", secondary: .init(usedPercent: 10, windowMins: 10_080), updatedMs: 40),
        AIQuota(provider: "Antigravity Claude and GPT", secondary: .init(usedPercent: 2, windowMins: 10_080), updatedMs: 40),
    ], server: remote, core: "core")
    #expect(mixedRows.count == 8)
    #expect(AIQuota.distinctAccountCount(in: mixedRows) == 5)
}

@Test func aiQuotaFormatsAccountEmailsDeduplicatesIdenticalLabelAndResolvesLegacyTemplates() throws {
    let server = HerdrServer(id: "m1", name: "mini-m1", kind: .ssh, address: "mini-m1")
    let templates = [
        HerdrClient.Template(
            name: "swarmhub-agy-4a8dc985a444",
            description: nil,
            error: nil,
            runtime: .init(
                harness: "Antigravity CLI",
                provider: "Google",
                model: nil,
                displayName: "Antigravity CLI (Apex)",
                managedAccountId: "4a8dc985a444"
            )
        ),
        HerdrClient.Template(
            name: "swarmhub-agy-999999abcdef",
            description: nil,
            error: nil,
            runtime: .init(
                harness: "Antigravity CLI",
                provider: "Google",
                model: nil,
                displayName: "Antigravity CLI (same@example.com)",
                managedAccountId: "999999abcdef"
            )
        ),
    ]

    let feed = Data("""
    [
      {"provider":"Antigravity Gemini","account_email":"konrad@gmail.com","secondary":{"used_percent":20,"window_mins":10080},"updated_ms":100},
      {"provider":"Antigravity Claude and GPT","template":"swarmhub-agy-4a8dc985a444","managed_account_id":"4a8dc985a444","account_email":"apexconsulting.bkk@gmail.com","secondary":{"used_percent":12,"window_mins":10080},"updated_ms":100},
      {"provider":"Antigravity Claude and GPT","account_email":"konrad@gmail.com","secondary":{"used_percent":5,"window_mins":10080},"updated_ms":100},
      {"provider":"Antigravity Gemini","template":"swarmhub-agy-4a8dc985a444","managed_account_id":"4a8dc985a444","account_email":"apexconsulting.bkk@gmail.com","secondary":{"used_percent":70,"window_mins":10080},"updated_ms":100},
      {"provider":"Antigravity Gemini","template":"swarmhub-agy-999999abcdef","managed_account_id":"999999abcdef","account_email":"same@example.com","secondary":{"used_percent":10,"window_mins":10080},"updated_ms":100},
      {"provider":"Codex","account_id":"9b626512-c590-4d67-9773-5573042f6233","account_email":"konrad@example.com","plan":"pro","secondary":{"used_percent":35,"window_mins":10080},"updated_ms":100}
    ]
    """.utf8)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let rows = AIQuota.rows(try decoder.decode([AIQuota].self, from: feed), server: server, core: "core", templates: templates)
    #expect(rows.count == 6)

    // Deterministic grouping: Default Antigravity buckets adjacent, then Apex adjacent, then same@example.com, then Codex.
    #expect(rows.map(\.id.provider) == [
        "Antigravity Claude and GPT",
        "Antigravity Gemini",
        "Antigravity Claude and GPT",
        "Antigravity Gemini",
        "Antigravity Gemini",
        "Codex",
    ])
    #expect(rows.map(\.id.template) == [
        nil,
        nil,
        "swarmhub-agy-4a8dc985a444",
        "swarmhub-agy-4a8dc985a444",
        "swarmhub-agy-999999abcdef",
        nil,
    ])

    // Default Antigravity shows "mini-m1 · Default (konrad@gmail.com)" when sibling accounts exist.
    #expect(rows[0].displaySourceLabel(hasMultipleAccountsForProvider: true) == "mini-m1 · Default (konrad@gmail.com)")
    // Older-server fallback resolves 4a8dc985a444 -> "Apex" from templates and combines with email.
    #expect(rows[2].displaySourceLabel(hasMultipleAccountsForProvider: true) == "mini-m1 · Apex (apexconsulting.bkk@gmail.com)")
    #expect(!rows[2].sourceLabel.contains("4a8dc985a444"))
    // Identical label and email do not duplicate.
    #expect(rows[4].displaySourceLabel(hasMultipleAccountsForProvider: true) == "mini-m1 · same@example.com")
    // Single default Codex account shows its email instead of raw UUID.
    #expect(rows[5].displaySourceLabel(hasMultipleAccountsForProvider: false) == "mini-m1 · konrad@example.com")
    #expect(!rows[5].sourceLabel.contains("9b626512"))

    // Legacy server without email for raw Codex UUID hides raw 36-char UUID cleanly.
    let legacyCodex = AIQuota.rows([
        AIQuota(provider: "Codex", accountId: "9b626512-c590-4d67-9773-5573042f6233", plan: "pro", updatedMs: 10)
    ], server: server, core: "core")
    #expect(legacyCodex[0].displaySourceLabel(hasMultipleAccountsForProvider: false) == "mini-m1 · Default")
    #expect(legacyCodex[0].displaySourceLabel(hasMultipleAccountsForProvider: true, hasMultipleDefaultAccountsForProvider: true) == "mini-m1 · Account 9b626512")

    // Popover ordering keeps active managed account's sibling Antigravity buckets adjacent at the top.
    let apexGemini = rows[3]
    let popoverOrdered = ComposerModelQuotaProjection.orderedPopoverQuotas(selected: apexGemini, all: rows)
    #expect(popoverOrdered.prefix(2).map(\.id.template) == ["swarmhub-agy-4a8dc985a444", "swarmhub-agy-4a8dc985a444"])
    #expect(popoverOrdered[0].id.provider == "Antigravity Gemini")
    #expect(popoverOrdered[1].id.provider == "Antigravity Claude and GPT")
    #expect(popoverOrdered[2].id.template == nil && popoverOrdered[3].id.template == nil)
}
