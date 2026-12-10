import Testing
@testable import AgentApp

struct ChatQuoteTests {
    @Test func quotesOneLine() {
        #expect(ChatQuote.appending("hello", to: "") == "> hello\n\n")
    }

    @Test func quotesEveryLineAndKeepsBlankLines() {
        #expect(ChatQuote.appending("first\r\n\r\n  second", to: "") == "> first\n>\n>   second\n\n")
    }

    @Test func trimsOuterWhitespaceAndIgnoresEmptySelections() {
        #expect(ChatQuote.appending(" \n hello \n\t", to: "") == "> hello\n\n")
        #expect(ChatQuote.appending(" \n\t", to: "draft") == "draft")
    }

    @Test func preservesTheExistingDraftAndSeparatesParagraphs() {
        #expect(ChatQuote.appending("excerpt", to: "draft  ") == "draft  \n\n> excerpt\n\n")
        #expect(ChatQuote.appending("excerpt", to: "draft\n") == "draft\n\n> excerpt\n\n")
        #expect(ChatQuote.appending("excerpt", to: "draft\n\n") == "draft\n\n> excerpt\n\n")
    }
}
