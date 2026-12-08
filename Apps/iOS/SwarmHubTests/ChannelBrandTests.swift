import Testing
@testable import SwarmHub

struct ChannelBrandTests {
    @Test func detectsBrandsAndParsesDraftCardsInTranscript() {
        #expect(ChannelBrand.detect(channel: "WhatsApp") == .whatsapp)
        #expect(ChannelBrand.detect(channel: "Gmail") == .gmail)
        #expect(ChannelBrand.detect(channel: "Email", from: "konrad@gmail.com") == .gmail)
        #expect(ChannelBrand.detect(channel: "Telegram") == .telegram)
        #expect(ChannelBrand.detect(channel: "Slack") == .slack)

        let blocks = Transcript.blocks("""
        Here is the message:

        ```draft
        Channel: WhatsApp
        From: +48 500 123 456
        To: Maya

        See you at 3pm!
        ```
        """)
        #expect(blocks.count == 2)
        if case .draft(let card) = blocks[1] {
            #expect(card.channel == "WhatsApp")
            #expect(card.from == "+48 500 123 456")
            #expect(card.to == "Maya")
            #expect(card.body == "See you at 3pm!")
            #expect(!card.isEmail)
        } else {
            Issue.record("Expected parsed draft block")
        }
    }

    @Test func alignsEmailChannelAndPreservesStandaloneLeadingFromLine() {
        let outlookBlocks = Transcript.blocks("""
        ```draft
        Channel: Outlook
        To: bob@example.com

        Quarterly update
        ```
        """)
        if case .draft(let card)? = outlookBlocks.first {
            #expect(card.isEmail)
            #expect(ChannelBrand.detect(channel: card.channel, from: card.from, isEmail: card.isEmail).isEmailChannel)
        } else {
            Issue.record("Expected Outlook draft block")
        }

        let legacyBlocks = Transcript.blocks("""
        ```draft
        From: the team
        Please review the attached notes.
        ```
        """)
        if case .draft(let card)? = legacyBlocks.first {
            #expect(card.from == nil)
            #expect(!card.isEmail)
            #expect(card.body == "From: the team\nPlease review the attached notes.")
        } else {
            Issue.record("Expected legacy draft block")
        }
    }
}
