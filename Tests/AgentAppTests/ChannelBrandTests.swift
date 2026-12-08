import Foundation
import Testing
@testable import AgentApp

struct ChannelBrandTests {
    @Test func detectsAllIntegrationBrandsCaseInsensitively() {
        #expect(ChannelBrand.detect(channel: "WhatsApp") == .whatsapp)
        #expect(ChannelBrand.detect(channel: "wa") == .whatsapp)
        #expect(ChannelBrand.detect(channel: "WhatsApp Business") == .whatsapp)

        #expect(ChannelBrand.detect(channel: "Gmail") == .gmail)
        #expect(ChannelBrand.detect(channel: "googlemail") == .gmail)
        #expect(ChannelBrand.detect(channel: "Email", from: "konrad@gmail.com") == .gmail)
        #expect(ChannelBrand.detect(channel: nil, from: "Team <team@googlemail.com>", isEmail: true) == .gmail)

        #expect(ChannelBrand.detect(channel: "Email", from: "alice@acme.io") == .email)
        #expect(ChannelBrand.detect(channel: "Work email") == .email)
        #expect(ChannelBrand.detect(channel: "SMTP") == .email)
        #expect(ChannelBrand.detect(channel: nil, isEmail: true) == .email)

        #expect(ChannelBrand.detect(channel: "Telegram") == .telegram)
        #expect(ChannelBrand.detect(channel: "TG") == .telegram)
        #expect(ChannelBrand.detect(channel: "Slack") == .slack)
        #expect(ChannelBrand.detect(channel: "Discord") == .discord)
        #expect(ChannelBrand.detect(channel: "LinkedIn") == .linkedin)
        #expect(ChannelBrand.detect(channel: "SMS") == .sms)
        #expect(ChannelBrand.detect(channel: "iMessage") == .sms)
        #expect(ChannelBrand.detect(channel: "X") == .twitter)
        #expect(ChannelBrand.detect(channel: "Twitter") == .twitter)

        #expect(ChannelBrand.detect(channel: "CustomWebhook") == .other)
        #expect(ChannelBrand.detect(channel: nil) == .other)
    }

    @Test func detectsBrandFromToolOrArgumentsHint() {
        #expect(ChannelBrand.detect(channel: "bash", hintText: "swarmhub-herdr propose-email --to a@b.com") == .email)
        #expect(ChannelBrand.detect(channel: "send_whatsapp_message", hintText: nil) == .whatsapp)
        #expect(ChannelBrand.detect(channel: "mcp_telegram", hintText: "{\"chat_id\": 123}") == .telegram)
        #expect(ChannelBrand.detect(channel: "bash", hintText: "git status") == .other)
    }

    @Test func parsesFromAccountAndDirectionOnNonEmailDrafts() {
        let wa = ChatCardParser.parse("""
        ```draft
        Channel: WhatsApp
        From: +48 500 123 456
        To: Maya
        Direction: outbound

        Hey Maya, running 5 min late!
        ```
        """)
        #expect(wa == [
            .draft(DraftCard(
                to: "Maya",
                subject: nil,
                body: "Hey Maya, running 5 min late!",
                channel: "WhatsApp",
                from: "+48 500 123 456",
                direction: "outbound"
            ))
        ])
        if case .draft(let card)? = wa.first {
            #expect(!card.isEmail)
            #expect(!card.isInbound)
        } else {
            Issue.record("Expected WhatsApp draft card")
        }

        let tgInbound = ChatCardParser.parse("""
        ```message
        Via: Telegram
        Account: @konrad
        To: @bot
        Direction: inbound

        Please summarize this thread.
        ```
        """)
        if case .draft(let card)? = tgInbound.first {
            #expect(card.channel == "Telegram")
            #expect(card.from == "@konrad")
            #expect(card.to == "@bot")
            #expect(card.isInbound)
            #expect(!card.isEmail)
        } else {
            Issue.record("Expected Telegram inbound card")
        }
    }

    @Test func keepsEmailVerificationSecurityWhenChannelOmittedOrGmail() {
        let gmailBlocks = ChatCardParser.parse("""
        ```draft
        Channel: Gmail
        From: me@gmail.com
        To: you@example.com

        Hello!
        ```
        """)
        if case .draft(let card)? = gmailBlocks.first {
            #expect(card.isEmail)
            #expect(ChannelBrand.detect(channel: card.channel, from: card.from, isEmail: card.isEmail) == .gmail)
        } else {
            Issue.record("Expected Gmail draft card")
        }

        let implicitEmail = ChatCardParser.parse("""
        ```draft
        From: alias@example.test
        To: bob@example.test

        Body
        ```
        """)
        if case .draft(let card)? = implicitEmail.first {
            #expect(card.isEmail)
            #expect(card.from == "alias@example.test")
        } else {
            Issue.record("Expected implicit email draft card")
        }
    }

    @Test func draftCardCodableBackwardsCompatibility() throws {
        let legacyJSON = #"{"to":"Maya","body":"Hi","channel":"WhatsApp"}"#
        let decoded = try JSONDecoder().decode(DraftCard.self, from: Data(legacyJSON.utf8))
        #expect(decoded.to == "Maya")
        #expect(decoded.channel == "WhatsApp")
        #expect(decoded.direction == nil)
        #expect(!decoded.isEmail)
    }
}
