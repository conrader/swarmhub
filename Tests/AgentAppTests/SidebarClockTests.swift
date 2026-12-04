import Combine
import Foundation
import Testing
@testable import AgentApp

// Working sidebar rows share one five-second clock; step and header timers tick every second only while a window
// can be seen (performance audit 2026-12-04, #14).

@MainActor @Suite struct SidebarClockTests {
    @Test func rowsShareOneTimerThatStopsWithTheLastRow() async throws {
        #expect(SidebarClock.interval == 5)
        let clock = SidebarClock(interval: 0.05)
        var first: [Date] = [], second: [Date] = []
        var rows: [AnyCancellable] = [clock.ticks.sink { first.append($0) }, clock.ticks.sink { second.append($0) }]
        try await waitUntil { first.count >= 2 && second.count >= 2 }
        #expect(Array(first.prefix(2)) == Array(second.prefix(2)), "both rows read the same tick")
        rows.removeAll()
        let stopped = first.count
        try await Task.sleep(for: .milliseconds(200))
        #expect(first.count == stopped, "no row, no ticks")
        var again = 0
        rows.append(clock.ticks.sink { _ in again += 1 })
        try await waitUntil { again >= 1 }
        rows.removeAll()
    }

    @Test func liveTimersTickEverySecondOnlyWhileShown() {
        #expect(LiveTick.interval(inFront: true) == 1)
        #expect(LiveTick.interval(inFront: false) >= 30)
    }
}
