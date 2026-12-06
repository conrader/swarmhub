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
