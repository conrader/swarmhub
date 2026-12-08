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
}
