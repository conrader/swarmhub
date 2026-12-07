import Foundation
import Testing
@testable import AgentApp

@MainActor struct BotExchangeCardTests {
    private func decodeExchange(_ json: String) throws -> HerdrClient.TeamPage.Exchange {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(HerdrClient.TeamPage.Exchange.self, from: Data(json.utf8))
    }

    // MARK: (a) TeamPage.Exchange decoding with and without `wakes`

    @Test func exchangeDecodesExplicitWakesFlag() throws {
        let wakingTell = try decodeExchange("""
        {"id":1,"from":{"name":"Jarvis"},"to":{"name":"Infra"},"kind":"tell","state":"sent","text":"Disk at 99%.","wakes":true}
        """)
        #expect(wakingTell.wakes == true)
        #expect(wakingTell.resolvedWakes(notify: false) == true)

        let quietTell = try decodeExchange("""
        {"id":2,"from":{"name":"Jarvis"},"to":{"name":"Infra"},"kind":"tell","state":"sent","text":"Deploy finished.","wakes":false}
        """)
        #expect(quietTell.wakes == false)
        #expect(quietTell.resolvedWakes(notify: true) == false, "server wakes=false wins over notify fallback")

        let accept = try decodeExchange("""
        {"id":3,"from":{"name":"Infra"},"to":{"name":"Jarvis"},"kind":"accept","state":"sent","text":"Accepted.","wakes":false}
        """)
        #expect(accept.wakes == false)
        #expect(accept.resolvedWakes(notify: false) == false)
    }

    @Test func exchangeWithoutWakesFallsBackCleanlyForOlderServers() throws {
        let cases: [(kind: String, notify: Bool, expectedWakes: Bool)] = [
            ("ask", false, true),
            ("handoff", false, true),
            ("reply", false, true),
            ("decline", false, true),
            ("accept", false, false),
            ("tell", false, false),
            ("tell", true, true),
        ]
        for (index, item) in cases.enumerated() {
            let exchange = try decodeExchange("""
            {"id":\(index + 10),"from":{"name":"Jarvis"},"to":{"name":"Infra"},"kind":"\(item.kind)","state":"sent","text":"Hello."}
            """)
            #expect(exchange.wakes == nil)
            #expect(
                exchange.resolvedWakes(notify: item.notify) == item.expectedWakes,
                "kind=\(item.kind) notify=\(item.notify) should resolve wakes=\(item.expectedWakes)"
            )
        }
    }

    // MARK: (b) Legacy herdrExchangeTitle parsing & structured metadata classification

    @Test func parsesLegacyHerdrExchangeTitleForAllKinds() throws {
        let cases: [(title: String, from: String, to: String, kind: String, expectedWakes: Bool)] = [
            ("Jarvis → Infra · Ask", "Jarvis", "Infra", "ask", true),
            ("Jarvis → Infra · Handoff", "Jarvis", "Infra", "handoff", true),
            ("Infra → Jarvis · Reply", "Infra", "Jarvis", "reply", true),
            ("Shop → Jarvis · Decline", "Shop", "Jarvis", "decline", true),
            ("Infra → Jarvis · Accept", "Infra", "Jarvis", "accept", false),
            ("Jarvis → Infra · Tell", "Jarvis", "Infra", "tell", false),
        ]

        for item in cases {
            let msg = ChatMessage(
                role: .system,
                content: "First sentence.\nSecond line.",
                metadata: ["herdrExchangeTitle": item.title]
            )
            let info = try #require(BotExchangeInfo(message: msg))
            #expect(info.from == item.from)
            #expect(info.to == item.to)
            #expect(info.kind == item.kind)
            #expect(info.wakes == item.expectedWakes, "legacy \(item.title) wakes should be \(item.expectedWakes)")
            #expect(info.summary == "First sentence.")
        }
    }

    @Test func structuredMetadataOverridesLegacyInferenceForAlertAndQuietTell() throws {
        let alertTell = ChatMessage(
            role: .system,
            content: "Disk at 99%.",
            metadata: [
                "herdrExchangeTitle": "Jarvis → Infra · Tell",
                "herdrExchangeFrom": "Jarvis",
                "herdrExchangeTo": "Infra",
                "herdrExchangeKind": "tell",
                "herdrExchangeState": "sent",
                "herdrExchangeWakes": "true",
                "herdrExchangeID": "42",
            ]
        )
        let alertInfo = try #require(BotExchangeInfo(message: alertTell))
        #expect(alertInfo.wakes == true)
        #expect(alertInfo.exchangeID == 42)
        #expect(alertInfo.state == "sent")

        let quietTell = ChatMessage(
            role: .system,
            content: "Deploy complete.",
            metadata: [
                "herdrExchangeTitle": "Jarvis → Infra · Tell",
                "herdrExchangeFrom": "Jarvis",
                "herdrExchangeTo": "Infra",
                "herdrExchangeKind": "tell",
                "herdrExchangeWakes": "false",
            ]
        )
        let quietInfo = try #require(BotExchangeInfo(message: quietTell))
        #expect(quietInfo.wakes == false)

        // Plain system message without exchange metadata returns nil.
        let ordinary = ChatMessage(role: .system, content: "Bot restarted.")
        #expect(BotExchangeInfo(message: ordinary) == nil)
    }

    // MARK: (c) Presentation labels, tooltips, and accessibility copy

    @Test func presentationLabelsAndAccessibilityCopy() {
        #expect(BotExchangeInfo.displayKind("ask") == "Ask")
        #expect(BotExchangeInfo.displayKind("handoff") == "Hand-off")
        #expect(BotExchangeInfo.displayKind("reply") == "Reply")
        #expect(BotExchangeInfo.displayKind("decline") == "Decline")
        #expect(BotExchangeInfo.displayKind("accept") == "Accept")
        #expect(BotExchangeInfo.displayKind("tell") == "Tell")

        let waking = BotExchangeInfo(
            from: "Jarvis",
            to: "Infra",
            kind: "handoff",
            wakes: true,
            body: "Restart nginx and verify port 443."
        )
        #expect(waking.deliveryLabel == "Wakes bot")
        #expect(waking.deliverySymbol == "bolt.fill")
        #expect(waking.deliveryTooltip == "Wakes Infra immediately to handle this")
        #expect(waking.routeTitle == "Jarvis → Infra")
        #expect(waking.accessibilityHeaderLabel == "Jarvis to Infra. Hand-off. Wakes bot. Restart nginx and verify port 443.")

        let passive = BotExchangeInfo(
            from: "Jarvis",
            to: "Infra",
            kind: "tell",
            wakes: false,
            body: "FYI: release notes are published."
        )
        #expect(passive.deliveryLabel == "For bot info")
        #expect(passive.deliverySymbol == "info.circle")
        #expect(passive.deliveryTooltip == "Shared for context — does not wake Infra")
        #expect(passive.accessibilityHeaderLabel == "Jarvis to Infra. Tell. For bot info. FYI: release notes are published.")
    }
}
