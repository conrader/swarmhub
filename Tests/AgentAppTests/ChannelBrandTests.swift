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

    @MainActor @Test(arguments: ["inbound", "incoming", "received"])
    func inboundMessagesAreReadOnlyAndExcludedFromSendAndOpenCards(direction: String) throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let source = ChatMessage(role: .assistant, content: """
        ```message
        Channel: WhatsApp
        From: +48 500 123 456
        Direction: \(direction)

        Hey, are we still on for 3pm?
        ```
        """)
        let bot = Bot(name: "Comms", messages: [source])
        store.bots = [bot]
        let target = ConversationActionTarget.bot(botID: bot.id)
        let block = try #require(ChatCardParser.parse(source.content).first)
        guard case .draft(let draft) = block else { Issue.record("Expected draft card"); return }

        #expect(draft.isInbound)
        let control = DraftCardSendControl.resolve(store: store, message: source, target: target, index: 0,
                                                   email: draft.isEmail, inbound: draft.isInbound)
        #expect(!control.canEdit)
        #expect(!control.canSend)

        let openCards = OpenCardIndex().cards(in: bot.messages, revision: 1)
        #expect(openCards.isEmpty)

        #expect(!store.performCardAction(target: target, sourceID: source.id, index: 0, expected: block))
        #expect(bot.messages.count == 1)
        #expect(source.metadata["draftSent.0"] == nil)
    }

    @MainActor @Test(arguments: ["Outlook", "outlook", "Google Mail", "Gmail", "Email", "SMTP", "IMAP"])
    func allEmailBrandedChannelsRequireSignedEmailApproval(channel: String) throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let source = ChatMessage(role: .assistant, content: """
        ```draft
        Channel: \(channel)
        To: bob@example.com

        Please approve this email.
        ```
        """)
        let bot = Bot(name: "Comms", messages: [source])
        store.bots = [bot]
        let target = ConversationActionTarget.bot(botID: bot.id)
        let block = try #require(ChatCardParser.parse(source.content).first)
        guard case .draft(let draft) = block else { Issue.record("Expected draft card"); return }

        let brand = ChannelBrand.detect(channel: draft.channel, from: draft.from, isEmail: draft.isEmail)
        #expect(brand.isEmailChannel)
        #expect(draft.isEmail)
        let control = DraftCardSendControl.resolve(store: store, message: source, target: target, index: 0,
                                                   email: draft.isEmail, inbound: draft.isInbound)
        #expect(!control.canEdit)
        #expect(!control.canSend)
        #expect(OpenCardIndex().cards(in: bot.messages, revision: 1).isEmpty)
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        #expect(!store.performCardAction(target: target, sourceID: source.id, index: 0, expected: block))
        #expect(source.metadata["draftSent.0"] == nil)
    }

    @MainActor @Test func emailPreviewDraftFenceIsExcludedFromNeedsAttentionAndHidesDisabledSendButton() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let source = ChatMessage(role: .assistant, content: """
        Once you approve the draft below, I will send it with attachments.

        ```draft
        channel: Email
        from: sender@example.com
        to: support@example.com
        subject: Re: Support update

        Hi team, please find the requested details attached.
        ```
        """)
        let bot = Bot(name: "Admin", backend: .herdr, messages: [source])
        store.bots = [bot]
        store.setHerdrServer(fixture.server.id, for: bot)
        let target = ConversationActionTarget.bot(botID: bot.id)
        let blocks = ChatCardParser.parseVisibleReply(source.content)
        guard blocks.indices.contains(1), case .draft(let draft) = blocks[1] else {
            Issue.record("Expected email draft fence at block 1")
            return
        }

        #expect(draft.isEmail)
        #expect(OpenCardIndex().cards(in: bot.messages, revision: 1).isEmpty)
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        #expect(store.attentionCache.snapshot([:]).count == 0)

        let control = DraftCardSendControl.resolve(store: store, message: source, target: target, index: 1,
                                                   email: draft.isEmail, inbound: draft.isInbound)
        #expect(!control.canEdit)
        #expect(!control.canSend)
        #expect(control.status == "Preview only — signed workspace approval required")

        let view = DraftCardView(message: source, target: target, index: 1, draft: draft, shownContent: source.content)
        try await withMountedBlock(view.environmentObject(store), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Email preview"))
            #expect(text.contains("Preview only"))
            #expect(text.contains("signed workspace approval required"))
            #expect(text.contains("Copy"))
            #expect(!text.contains("Send"))
            #expect(!text.contains("Edit"))
        }
    }

    @MainActor @Test func questionWithEmailPreviewDraftFenceProducesZeroOpenCards() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let questionAfterFence = ChatMessage(role: .assistant, content: """
        ```draft
        channel: Email
        from: sender@example.com
        to: support@example.com
        subject: Re: Support update

        Hi team, please find the requested details attached.
        ```

        Should I send this email?
        """)
        let questionBeforeFence = ChatMessage(role: .assistant, content: """
        Should I send this email?

        ```draft
        channel: Email
        from: sender@example.com
        to: support@example.com
        subject: Re: Support update

        Hi team, please find the requested details attached.
        ```
        """)
        let bot = Bot(name: "Admin", backend: .herdr, messages: [questionAfterFence, questionBeforeFence])
        store.bots = [bot]

        let openCards = OpenCardIndex().cards(in: bot.messages, revision: 1)
        #expect(openCards.isEmpty)
        #expect(!openCards.contains { $0.kind == .message || $0.kind == .inferredChoice })
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        #expect(store.attentionCache.snapshot([:]).count == 0)
    }

    @Test func standaloneLeadingFromLineWithoutHeaderBlockStaysInBody() {
        let legacyBody = ChatCardParser.parse("""
        ```draft
        From: the team
        Please review the attached notes.
        ```
        """)
        if case .draft(let card)? = legacyBody.first {
            #expect(card.from == nil)
            #expect(!card.isEmail)
            #expect(card.body == "From: the team\nPlease review the attached notes.")
        } else {
            Issue.record("Expected legacy draft card")
        }

        let blankLineHeader = ChatCardParser.parse("""
        ```draft
        From: Alice

        Please review the attached notes.
        ```
        """)
        if case .draft(let card)? = blankLineHeader.first {
            #expect(card.from == "Alice")
            #expect(card.isEmail)
            #expect(card.body == "Please review the attached notes.")
        } else {
            Issue.record("Expected header-block draft card")
        }

        let accompaniedByTo = ChatCardParser.parse("""
        ```draft
        From: +48 500 123 456
        To: Maya
        Running 5 minutes late.
        ```
        """)
        if case .draft(let card)? = accompaniedByTo.first {
            #expect(card.from == "+48 500 123 456")
            #expect(card.to == "Maya")
            #expect(card.body == "Running 5 minutes late.")
        } else {
            Issue.record("Expected To-accompanied draft card")
        }

        let emailFence = ChatCardParser.parse("""
        ```email
        From: alice@example.com
        Hello!
        ```
        """)
        if case .draft(let card)? = emailFence.first {
            #expect(card.from == "alice@example.com")
            #expect(card.isEmail)
            #expect(card.body == "Hello!")
        } else {
            Issue.record("Expected email fence draft card")
        }
    }

    @Test func brandedSendButtonBackgroundMeetsWcagAAContrast() {
        func linearize(_ channel: Double) -> Double {
            channel <= 0.04045 ? channel / 12.92 : pow((channel + 0.055) / 1.055, 2.4)
        }
        func relativeLuminance(_ hex: UInt32) -> Double {
            let r = linearize(Double((hex >> 16) & 0xFF) / 255.0)
            let g = linearize(Double((hex >> 8) & 0xFF) / 255.0)
            let b = linearize(Double(hex & 0xFF) / 255.0)
            return 0.2126 * r + 0.7152 * g + 0.0722 * b
        }
        func contrastWithWhite(_ hex: UInt32) -> Double {
            1.05 / (relativeLuminance(hex) + 0.05)
        }

        for brand in ChannelBrand.allCases {
            let hex = brand.buttonBackgroundHex
            #expect(contrastWithWhite(hex.light) >= 4.5, "Light button contrast failed for \(brand)")
            #expect(contrastWithWhite(hex.dark) >= 4.5, "Dark button contrast failed for \(brand)")
        }
    }
}
