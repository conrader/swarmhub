import Foundation
import Testing
@testable import AgentApp

@Suite struct ComposerContextUsageTests {
    private func usage(_ used: Int64?, window: Int64? = 100) -> HerdrClient.SessionUsage {
        HerdrClient.SessionUsage(contextTokens: used, windowTokens: window, totalTokens: 10_000, opencodeCostUsd: nil)
    }

    @Test func unknownContextHasNoRing() {
        #expect(ComposerContextUsageReading(usage: nil) == nil)
        #expect(ComposerContextUsageReading(usage: usage(nil)) == nil)
        #expect(ComposerContextUsageReading(usage: usage(25, window: nil)) == nil)
        #expect(ComposerContextUsageReading(usage: usage(25, window: 0)) == nil)
        #expect(ComposerContextUsageReading(usage: usage(-1)) == nil)
    }

    @Test func ringUsesReportedPercentAndThresholds() throws {
        let cases: [(Int64, Int, ComposerContextUsageReading.Level)] = [
            (0, 0, .normal), (74, 74, .normal), (75, 75, .amber), (89, 89, .amber),
            (90, 90, .caution), (100, 100, .caution), (110, 100, .caution)
        ]
        for (used, percent, level) in cases {
            let reading = try #require(ComposerContextUsageReading(usage: usage(used)))
            #expect(reading.percent == percent)
            #expect(reading.progress == Double(percent) / 100)
            #expect(reading.level == level)
        }
    }

    @Test func popoverShowsExactContextTokensAndCompactAvailability() throws {
        let reading = try #require(ComposerContextUsageReading(usage: usage(9001, window: 10_000)))
        #expect(reading.details == "\(9001.formatted()) / \(10_000.formatted()) tokens (90%)")
        #expect(ChatSummaryActionState(available: true, busy: false, preparing: false) == .ready)
        #expect(ChatSummaryActionState(available: true, busy: true, preparing: false) == .busy)
        #expect(ChatSummaryActionState(available: false, busy: false, preparing: false) == .unavailable)
        #expect(ChatSummaryActionState(available: true, busy: false, preparing: true) == .preparing)
    }
}
