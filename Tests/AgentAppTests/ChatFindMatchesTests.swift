import Foundation
import Testing
@testable import AgentApp

struct ChatFindMatchesTests {
    @Test func countsRenderedMatchesInTranscriptOrder() {
        let first = UUID(), last = UUID()
        var find = ChatFindMatches()
        find.update(query: "cat", rows: [(first, "cat 🌿 cat"), (last, "bobcat")])
        #expect(find.matches.map(\.row) == [first, first, last])
        #expect(find.matches.map(\.range.location) == [0, 7, 3])
        #expect(find.countLabel == "1 of 3")
    }

    @Test func wrapsBothWays() {
        var find = ChatFindMatches()
        find.update(query: "a", rows: [(UUID(), "aaa")])
        find.step(-1)
        #expect(find.countLabel == "3 of 3")
        find.step(1)
        #expect(find.countLabel == "1 of 3")
        find.step(1)
        #expect(find.countLabel == "2 of 3")
    }

    @Test func emptyQueryClearsMatches() {
        var find = ChatFindMatches()
        let rows = [(UUID(), "test")]
        find.update(query: "test", rows: rows)
        find.update(query: "", rows: rows)
        find.step(1)
        #expect(find.current == nil)
        #expect(find.countLabel == "0 of 0")
    }

    @Test func matchesRegardlessOfCaseAndKeepsCurrentOnRefresh() {
        var find = ChatFindMatches()
        let row = UUID()
        find.update(query: "café", rows: [(row, "CAFÉ Café")])
        #expect(find.matches.count == 2)
        find.step(1)
        find.update(query: "café", rows: [(row, "CAFÉ Café café")], keepingCurrent: true)
        #expect(find.countLabel == "2 of 3")
    }
}
