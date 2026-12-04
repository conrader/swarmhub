import Foundation
import Testing
@testable import AgentApp

// The polling fallback reads a turn every second while it hears something, and backs off to every three seconds
// while it is quiet (performance audit 2026-12-04, #15).

@Suite struct PolledReplyCadenceTests {
    @Test func pollingStartsAtASecondAndBacksOffWhileQuiet() throws {
        let client = HerdrClient(baseURL: try #require(URL(string: "http://127.0.0.1:8787")), token: "t")
        #expect(client.polledReplyInterval == .seconds(1))
        var delay = client.polledReplyInterval
        var seen: [Duration] = []
        for _ in 0..<4 { delay = client.nextPolledReplyDelay(after: delay, heard: false); seen.append(delay) }
        #expect(seen == [.seconds(2), .seconds(3), .seconds(3), .seconds(3)])
        #expect(client.nextPolledReplyDelay(after: delay, heard: true) == .seconds(1))
        // A check that shortens the interval shortens both ends.
        var quick = client
        quick.pollInterval = .milliseconds(4)
        #expect(quick.polledReplyInterval == .milliseconds(10) && quick.nextPolledReplyDelay(after: .milliseconds(25), heard: false) == .milliseconds(30))
    }
}
