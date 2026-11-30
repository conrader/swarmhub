import Foundation
import Testing
@testable import AgentApp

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

@Test func aiQuotaKeepsTheNewestReadingPerProviderAcrossServers() {
    let old = AIQuota(provider: "Codex", secondary: .init(usedPercent: 10, windowMins: 10080), updatedMs: 1)
    let new = AIQuota(provider: "Codex", secondary: .init(usedPercent: 30, windowMins: 10080), updatedMs: 2)
    let claude = AIQuota(provider: "Claude", secondary: .init(usedPercent: 5, windowMins: 10080), updatedMs: 1)
    let merged = AIQuota.merged([[new], [old, claude]])
    #expect(merged.map(\.provider) == ["Claude", "Codex"] && merged.last?.weekly?.usedPercent == 30)
    #expect(AIQuota.level(79) == .normal && AIQuota.level(80) == .high && AIQuota.level(95) == .critical)
}
