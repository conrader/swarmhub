import Foundation
import Testing
@testable import AgentApp

// Working sidebar rows share one five-second clock; step and header timers tick every second only while the app
// is in front (performance audit 2026-12-04, #14).

@MainActor @Suite struct SidebarClockTests {
    @Test func oneClockRunsOnlyWhileARowWatchesIt() {
        #expect(SidebarClock.interval == 5)
        var stamp = Date(timeIntervalSince1970: 1_000)
        let clock = SidebarClock(now: { stamp })
        #expect(!clock.isRunning)
        clock.join(); clock.join()
        #expect(clock.isRunning && clock.now == stamp)
        stamp += 5
        clock.tick()
        #expect(clock.now == stamp)
        stamp += 1
        clock.join()
        #expect(clock.now == stamp, "a row that starts working reads the time at once")
        clock.leave(); clock.leave()
        #expect(clock.isRunning)
        clock.leave()
        #expect(!clock.isRunning)
        clock.leave()
        clock.join()
        #expect(clock.isRunning, "an extra leave never stops a clock a row still needs")
    }

    @Test func liveTimersTickEverySecondOnlyInFront() {
        #expect(LiveTick.interval(inFront: true) == 1)
        #expect(LiveTick.interval(inFront: false) >= 30)
    }
}
