import Combine
import Foundation
import Testing
@testable import AgentApp

// Background polling slows down while the app is inactive or every window is hidden, and keeps its pace while it is
// in front (performance audit 2026-12-04, #10).

@MainActor @Suite struct PollCadenceTests {
    @Test func intervalsStretchOnlyInTheBackground() {
        #expect(PollCadence.interval(.seconds(5), background: false) == .seconds(5))
        #expect(PollCadence.interval(.seconds(2), background: false) == .seconds(2))
        #expect(PollCadence.interval(.seconds(5), background: true) == .seconds(5) * PollCadence.backgroundFactor)
        #expect((5...10).contains(PollCadence.backgroundFactor))
    }

    @Test func helperPollWakesForTheNextDueRead() {
        let start = ContinuousClock.now
        let often = Duration.seconds(3), seldom = Duration.seconds(12)
        // In front it keeps looking every second, whatever is due.
        #expect(PollCadence.helperPollPause(now: start, last: ["a": start], reading: [], watch: ["a": false],
                                            often: often, seldom: seldom, background: false) == .seconds(1))
        // Behind, it sleeps until the soonest stretched read is due.
        let behind = PollCadence.helperPollPause(now: start + .seconds(4), last: ["a": start, "b": start], reading: [],
                                                 watch: ["a": false, "b": true], often: often, seldom: seldom, background: true)
        #expect(behind == often * PollCadence.backgroundFactor - .seconds(4))
        // A server never read is due now, but the loop never spins faster than once a second.
        #expect(PollCadence.helperPollPause(now: start, last: [:], reading: [], watch: ["a": false],
                                            often: often, seldom: seldom, background: true) == .seconds(1))
        // A server being read now does not count; with nothing to read, it looks again after a stretched slow read.
        #expect(PollCadence.helperPollPause(now: start, last: [:], reading: ["a"], watch: ["a": true],
                                            often: often, seldom: seldom, background: true) == seldom * PollCadence.backgroundFactor)
        #expect(PollCadence.helperPollPause(now: start, last: [:], reading: [], watch: [:],
                                            often: often, seldom: seldom, background: true) == seldom * PollCadence.backgroundFactor)
    }

    @Test func aPauseInTheBackgroundEndsWhenTheAppComesBack() async throws {
        let visible = CurrentValueSubject<Bool, Never>(true)
        let cadence = AppForeground(visible: visible.eraseToAnyPublisher())
        #expect(!cadence.isBackground)
        let clock = ContinuousClock()
        var started = clock.now
        try await cadence.pause(.milliseconds(20))
        #expect(clock.now - started < .seconds(1))

        visible.send(false)
        #expect(cadence.isBackground)
        started = clock.now
        try await cadence.pause(.milliseconds(20))
        #expect(clock.now - started >= .milliseconds(20) * PollCadence.backgroundFactor)

        started = clock.now
        let waiting = Task { try await cadence.pause(.seconds(60)) }
        try await Task.sleep(for: .milliseconds(50))
        visible.send(true)
        try await waiting.value
        #expect(clock.now - started < .seconds(5) && !cadence.isBackground)

        visible.send(false)
        let cancelled = Task { try await cadence.pause(.seconds(60)) }
        try await Task.sleep(for: .milliseconds(50))
        cancelled.cancel()
        await #expect(throws: CancellationError.self) { try await cancelled.value }
    }
}
